// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Views share one diff per worktree, source and generation. A newer generation replaces
//! the cached model while existing views can keep using the old one.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use ned_base::{BatchLimits, CancelToken, Generation, batch_channel};
use ned_text::diff::words_of;
use ned_text::{Text, line_diff};
use parking_lot::{Mutex, RwLock};
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use tokio_util::bytes::Bytes;

use crate::blobs::BlobCache;
use crate::cli::{GitOutput, Invocation, OUTPUT_LIMIT};
use crate::error::GitError;
use crate::gutter::offset;
use crate::ops::DiffQuery;
use crate::parse::diff::{self, DiffSet, FileDiff, Hunk, LineKind};
use crate::parse::quoted_path::RepoPath;
use crate::parse::status_v2::Code;
use crate::repo::{ReadQuery, RepoHandle, actor, class::Classes};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DiffSource {
    Unstaged,
    Staged,
    /// Arguments start with the subcommand. `worktree` describes the new side.
    Query {
        args: Arc<[OsString]>,
        worktree: bool,
    },
}

impl DiffSource {
    pub fn new_side_is_worktree(&self) -> bool {
        match self {
            DiffSource::Unstaged => true,
            DiffSource::Staged => false,
            DiffSource::Query { worktree, .. } => *worktree,
        }
    }
}

/// Both names keep rename detection intact. Git treats the paths literally.
struct FilePatch {
    source: DiffSource,
    path: RepoPath,
    orig: Option<RepoPath>,
}

impl ReadQuery for FilePatch {
    type Output = Option<FileDiff>;

    fn invocation(&self) -> Invocation {
        let files: Vec<_> = self.orig.iter().chain([&self.path]).cloned().collect();
        let inv = match &self.source {
            DiffSource::Query { args, .. } => {
                let mut argv: Vec<_> = args.iter().take_while(|a| *a != "--").cloned().collect();
                argv.extend(["--no-ext-diff", "--no-prefix", "--"].map(OsString::from));
                argv.extend(files.iter().map(RepoPath::to_os_string));
                Invocation::new(Classes::READ | Classes::READ_INDEX, argv).patch_format()
            }
            DiffSource::Staged | DiffSource::Unstaged => {
                actor::diff_invocation(self.source == DiffSource::Staged, Some(&files))
            }
        };
        // A single file opened by the user may itself exceed the eager read limit.
        inv.limit(u32::MAX as usize)
    }

    fn parse(self, out: GitOutput) -> Result<Self::Output, GitError> {
        let raw = out.complete_stdout("diff")?;
        let diff = match self.source {
            DiffSource::Unstaged => diff::index_diff(&raw, false, false),
            DiffSource::Staged | DiffSource::Query { .. } => diff::parse(&raw),
        };
        Ok(diff.files.into_iter().find(|f| f.path == self.path))
    }
}

struct DiffNames(Arc<[OsString]>);

impl ReadQuery for DiffNames {
    type Output = Vec<FileDiff>;

    fn invocation(&self) -> Invocation {
        let mut args = self.0.iter();
        let mut argv: Vec<_> = args.next().cloned().into_iter().collect();
        if argv.first().is_some_and(|a| a == "show") {
            argv.push("--format=".into());
        }
        argv.extend(["--no-ext-diff", "--name-status", "-z"].map(OsString::from));
        for arg in args.by_ref() {
            if arg != "-p" && arg != "--patch" && arg != "--format=" {
                argv.push(arg.clone());
            }
            if arg == "--" {
                break;
            }
        }
        argv.extend(args.cloned());
        Invocation::new(Classes::READ | Classes::READ_INDEX, argv)
    }

    fn parse(self, out: GitOutput) -> Result<Self::Output, GitError> {
        let raw = out.complete_stdout("diff")?;
        Ok(name_status(&raw))
    }
}

/// Parse `--name-status -z`, retaining both paths of a rename or copy.
pub fn name_status(raw: &[u8]) -> Vec<FileDiff> {
    let mut fields = raw.split(|&b| b == 0).filter(|field| !field.is_empty());
    let mut files = Vec::new();
    while let Some(kind) = fields.next() {
        let Some(code) = kind.first().copied().and_then(Code::parse) else {
            break;
        };
        let orig = if matches!(code, Code::Renamed | Code::Copied) {
            fields.next().map(RepoPath::from_bytes)
        } else {
            None
        };
        let Some(path) = fields.next() else { break };
        if let Some(mut file) = FileDiff::deferred(RepoPath::from_bytes(path), code) {
            file.orig = orig;
            files.push(file);
        }
    }
    files
}

/// One-based line numbers, absent on the side the line does not belong to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Row {
    pub kind: LineKind,
    pub old: Option<u32>,
    pub new: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HunkRows {
    pub rows: Box<[Row]>,
}

/// Changed byte ranges exclude the `+` or `-` prefix. Pure additions and deletions have no ranges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Refinement {
    pub lines: Box<[Box<[Range<u32>]>]>,
}

/// Pairs of body line indices, with `None` for a filler row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Alignment {
    pub rows: Box<[(Option<u32>, Option<u32>)]>,
}

#[derive(Debug, Default)]
struct HunkCache {
    rows: OnceLock<Arc<HunkRows>>,
    refinement: OnceLock<Arc<Refinement>>,
    alignment: OnceLock<Arc<Alignment>>,
}

#[derive(Debug)]
pub struct ModelFile {
    diff: FileDiff,
    hunks: Box<[HunkCache]>,
    stat: OnceLock<(u32, u32)>,
    stored: [OnceLock<(Arc<str>, u64)>; 2],
}

impl ModelFile {
    fn new(diff: FileDiff) -> ModelFile {
        let hunks = diff.hunks.iter().map(|_| HunkCache::default()).collect();
        ModelFile {
            diff,
            hunks,
            stat: OnceLock::new(),
            stored: Default::default(),
        }
    }

    pub fn diff(&self) -> &FileDiff {
        &self.diff
    }

    pub fn rows(&self, hunk: usize) -> Option<Arc<HunkRows>> {
        let (cache, h) = self.hunk(hunk)?;
        Some(Arc::clone(
            cache.rows.get_or_init(|| Arc::new(rows_of(&self.diff, h))),
        ))
    }

    /// Call on the CPU pool. The first request runs the token diff and caches it for all views.
    pub fn refinement(&self, hunk: usize) -> Option<Arc<Refinement>> {
        let (cache, h) = self.hunk(hunk)?;
        Some(Arc::clone(
            cache
                .refinement
                .get_or_init(|| Arc::new(refine_hunk(&self.diff, h))),
        ))
    }

    pub fn refinement_if_ready(&self, hunk: usize) -> Option<Arc<Refinement>> {
        self.hunks.get(hunk)?.refinement.get().cloned()
    }

    pub fn alignment(&self, hunk: usize) -> Option<Arc<Alignment>> {
        let (cache, h) = self.hunk(hunk)?;
        Some(Arc::clone(
            cache.alignment.get_or_init(|| Arc::new(align(&self.diff, h))),
        ))
    }

    pub fn stat(&self) -> (u32, u32) {
        *self.stat.get_or_init(|| stat_of(&self.diff))
    }

    /// Views read the worktree side through the editor's filesystem.
    pub async fn stored_side(
        &self,
        blobs: &BlobCache,
        new_side: bool,
        cancel: CancelToken,
    ) -> Result<Option<Bytes>, GitError> {
        let (old, new) = blob_ids(&self.diff);
        let Some(id) = (if new_side { new } else { old }) else {
            return Ok(None);
        };
        blobs
            .stored_side(&id, &self.stored[usize::from(new_side)], cancel)
            .await
    }

    pub fn stored_id(&self, new_side: bool) -> Option<Arc<str>> {
        let (oid, _) = self.stored[usize::from(new_side)].get()?;
        Some(Arc::clone(oid))
    }

    fn hunk(&self, hunk: usize) -> Option<(&HunkCache, &Hunk)> {
        Some((self.hunks.get(hunk)?, self.diff.hunks.get(hunk)?))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Progress {
    pub files: usize,
    /// Includes failed and cancelled streams.
    pub done: bool,
    /// Only a successful read confirms the file list is complete.
    pub succeeded: bool,
    /// A stopped query waits for an explicit retry.
    pub cancelled: bool,
}

impl Progress {
    pub fn failed(self) -> bool {
        self.cancelled || (self.done && !self.succeeded)
    }
}

#[derive(Debug, Default)]
struct Filled {
    files: Vec<Arc<ModelFile>>,
    truncated: bool,
    error: Option<Arc<str>>,
}

#[derive(Debug)]
pub struct DiffModel {
    source: DiffSource,
    generation: Generation,
    worktree: PathBuf,
    filled: RwLock<Filled>,
    progress: watch::Sender<Progress>,
    cancel: CancelToken,
}

impl Drop for DiffModel {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl DiffModel {
    fn new(worktree: &Path, generation: Generation, source: DiffSource) -> DiffModel {
        DiffModel {
            source,
            generation,
            worktree: worktree.to_path_buf(),
            filled: RwLock::default(),
            progress: watch::Sender::new(Progress::default()),
            cancel: CancelToken::detached(),
        }
    }

    pub fn source(&self) -> &DiffSource {
        &self.source
    }

    /// For a query, the last generation that replaced a dependency of the diff.
    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub fn worktree(&self) -> &Path {
        &self.worktree
    }

    pub fn files(&self) -> Vec<Arc<ModelFile>> {
        self.filled.read().files.clone()
    }

    pub fn file(&self, i: usize) -> Option<Arc<ModelFile>> {
        self.filled.read().files.get(i).cloned()
    }

    pub fn len(&self) -> usize {
        self.filled.read().files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn progress(&self) -> Progress {
        let mut progress = *self.progress.borrow();
        // The process log can stop Git before the last batch has drained.
        progress.cancelled |= !progress.done && self.cancel.is_cancelled();
        progress
    }

    /// A stopped query waits for the user even if a dependency just changed.
    pub fn needs_refresh(&self, generation: Generation, depends: bool) -> bool {
        let progress = self.progress();
        !progress.cancelled && self.generation < generation && (depends || progress.failed())
    }

    pub fn subscribe(&self) -> watch::Receiver<Progress> {
        self.progress.subscribe()
    }

    pub fn error(&self) -> Option<Arc<str>> {
        self.filled.read().error.clone()
    }

    pub fn truncated(&self) -> bool {
        self.filled.read().truncated
    }

    /// Loading a file on expansion preserves its index in the model.
    pub async fn load_file(&self, repo: &RepoHandle, i: usize, cancel: CancelToken) -> Result<(), GitError> {
        let Some(file) = self.file(i).filter(|f| f.diff.is_deferred()) else {
            return Ok(());
        };
        let query = FilePatch {
            source: self.source.clone(),
            path: file.diff.path.clone(),
            orig: file.diff.orig.clone(),
        };
        if let Some(diff) = repo.read(query, cancel).await? {
            self.filled.write().files[i] = Arc::new(ModelFile::new(diff));
        }
        Ok(())
    }

    fn push(&self, files: Vec<FileDiff>) {
        let count = {
            let mut filled = self.filled.write();
            filled
                .files
                .extend(files.into_iter().map(|f| Arc::new(ModelFile::new(f))));
            filled.files.len()
        };
        self.progress.send_modify(|p| p.files = count);
    }

    fn finish(&self, error: Option<&GitError>) {
        if let Some(err) = error.filter(|e| !matches!(e, GitError::Cancelled)) {
            self.filled.write().error = Some(Arc::from(err.to_string()));
        }
        self.progress.send_modify(|p| {
            p.done = true;
            p.cancelled = self.cancel.is_cancelled()
                || matches!(error, Some(GitError::Cancelled | GitError::Stopped { .. }));
            p.succeeded = error.is_none() && !p.cancelled;
        });
    }
}

#[derive(Debug)]
pub struct DiffModels {
    rt: Handle,
    models: Mutex<HashMap<(PathBuf, DiffSource), Weak<DiffModel>>>,
}

impl DiffModels {
    pub fn new(rt: Handle) -> DiffModels {
        DiffModels {
            rt,
            models: Mutex::default(),
        }
    }

    pub fn of_set(
        &self,
        worktree: &Path,
        generation: Generation,
        source: DiffSource,
        set: &DiffSet,
    ) -> Arc<DiffModel> {
        self.get_or_make(worktree, generation, source, |model| {
            model.filled.write().truncated = set.truncated;
            model.push(set.files.clone());
            model.finish(None);
        })
    }

    pub fn query(
        &self,
        repo: &RepoHandle,
        generation: Generation,
        args: Arc<[OsString]>,
        worktree: bool,
    ) -> Arc<DiffModel> {
        let source = DiffSource::Query { args, worktree };
        self.get_or_make(&repo.paths().worktree, generation, source, |model| {
            self.fill(repo, model);
        })
    }

    pub fn current(&self, worktree: &Path, source: &DiffSource) -> Option<Arc<DiffModel>> {
        let key = (worktree.to_path_buf(), source.clone());
        self.models.lock().get(&key)?.upgrade()
    }

    /// A new checkout at this path starts a separate generation sequence.
    pub fn forget(&self, worktree: &Path) {
        self.models.lock().retain(|(root, _), _| root != worktree);
    }

    fn get_or_make(
        &self,
        worktree: &Path,
        generation: Generation,
        source: DiffSource,
        make: impl FnOnce(&Arc<DiffModel>),
    ) -> Arc<DiffModel> {
        let key = (worktree.to_path_buf(), source);
        let mut models = self.models.lock();
        models.retain(|_, model| model.strong_count() > 0);
        if let Some(model) = models.get(&key).and_then(Weak::upgrade)
            && model.generation >= generation
            && !model.progress().failed()
        {
            return model;
        }
        let model = Arc::new(DiffModel::new(&key.0, generation, key.1.clone()));
        if matches!(key.1, DiffSource::Query { .. }) {
            // Only the winner may start a stream.
            make(&model);
        } else {
            // Cloning a snapshot and preparing every hunk can take a long time.
            drop(models);
            make(&model);
            models = self.models.lock();
            if let Some(winner) = models.get(&key).and_then(Weak::upgrade)
                && winner.generation >= generation
            {
                drop(models);
                return winner;
            }
        }
        models.insert(key, Arc::downgrade(&model));
        model
    }

    fn fill(&self, repo: &RepoHandle, model: &Arc<DiffModel>) {
        let DiffSource::Query { args, .. } = &model.source else {
            return;
        };
        let wake = Arc::new(Notify::new());
        let woken = Arc::clone(&wake);
        let (sink, source) =
            batch_channel::<DiffSet>(BatchLimits::BYTES, Arc::new(move || woken.notify_one()));
        let mut query = DiffQuery::new(args.iter().cloned());
        query.stream_limit = Some(OUTPUT_LIMIT);
        let handle = crate::repo::lanes::stream(repo.ctx(), query, sink, model.cancel.clone());
        let repo = repo.clone();
        let names = DiffNames(Arc::clone(args));
        let cancel = model.cancel.clone();
        // The task holds the model weakly: dropping the last view's model cancels the stream.
        let weak = Arc::downgrade(model);
        self.rt.spawn(async move {
            let mut truncated = false;
            loop {
                while let Some(mut batch) = source.take() {
                    let Some(model) = weak.upgrade() else {
                        return;
                    };
                    if batch.truncated {
                        truncated = true;
                        model.filled.write().truncated = true;
                        handle.cancel();
                    }
                    model.push(std::mem::take(&mut batch.files));
                }
                if source.is_finished() {
                    break;
                }
                wake.notified().await;
            }
            let mut ended = handle.finished().await;
            if truncated && !cancel.is_cancelled() {
                ended = repo.read_with_stop(names, cancel).await.map(|mut files| {
                    if let Some(model) = weak.upgrade() {
                        let seen: HashSet<_> = model.files().iter().map(|f| f.diff.path.clone()).collect();
                        files.retain(|f| !seen.contains(&f.path));
                        model.push(files);
                    }
                });
            }
            if let Some(model) = weak.upgrade() {
                model.finish(ended.as_ref().err());
            }
        });
    }
}

/// IDs may be abbreviated. All zeros indicate a missing side.
pub fn blob_ids(diff: &FileDiff) -> (Option<String>, Option<String>) {
    let (old, new) = diff.blobs().unwrap_or(("", ""));
    let id = |s: &str| (!s.is_empty() && !s.bytes().all(|b| b == b'0')).then(|| s.to_owned());
    (id(old), id(new))
}

fn rows_of(diff: &FileDiff, hunk: &Hunk) -> HunkRows {
    let rows = numbered_lines(diff, hunk).map(|(row, _)| row).collect();
    HunkRows { rows }
}

/// Pair each source position with the original prefixed line, before display conversion.
pub fn numbered_lines<'a>(diff: &'a FileDiff, hunk: &'a Hunk) -> impl Iterator<Item = (Row, &'a [u8])> {
    let (mut old, mut new) = (hunk.old.0, hunk.new.0);
    diff.hunk_lines(hunk).map(move |line| {
        let row = Row {
            kind: line.kind,
            // Combined diffs have a separate old line number for each parent.
            old: (!diff.combined && matches!(line.kind, LineKind::Context | LineKind::Removed))
                .then_some(old),
            new: matches!(line.kind, LineKind::Context | LineKind::Added).then_some(new),
        };
        old += u32::from(row.old.is_some());
        new += u32::from(row.new.is_some());
        (row, line.text)
    })
}

fn change_blocks(kinds: &[LineKind]) -> Vec<(Range<usize>, Range<usize>)> {
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < kinds.len() {
        if !matches!(kinds[i], LineKind::Removed | LineKind::Added) {
            i += 1;
            continue;
        }
        let removed = run(kinds, &mut i, LineKind::Removed);
        let added = run(kinds, &mut i, LineKind::Added);
        blocks.push((removed, added));
    }
    blocks
}

/// Include a trailing `\ No newline` marker in the preceding run.
fn run(kinds: &[LineKind], i: &mut usize, kind: LineKind) -> Range<usize> {
    let start = *i;
    while *i < kinds.len() && (kinds[*i] == kind || (kinds[*i] == LineKind::NoNewline && *i > start)) {
        *i += 1;
    }
    start..*i
}

/// Count additions and removals against the first parent for `git show --cc --stat`.
pub fn stat_of(diff: &FileDiff) -> (u32, u32) {
    let mut stat = (0u32, 0u32);
    for hunk in &diff.hunks {
        for line in diff.hunk_lines(hunk) {
            match LineKind::of_prefix(line.text.get(..1).unwrap_or_default()) {
                LineKind::Added => stat.0 += 1,
                LineKind::Removed => stat.1 += 1,
                LineKind::Context | LineKind::NoNewline => {}
            }
        }
    }
    stat
}

/// Run large hunks on the CPU pool. This computes the token diff synchronously.
pub fn refine_hunk(diff: &FileDiff, hunk: &Hunk) -> Refinement {
    let lines: Vec<(LineKind, String)> = diff
        .hunk_lines(hunk)
        .map(|l| (l.kind, String::from_utf8_lossy(l.text).into_owned()))
        .collect();
    Refinement {
        lines: refine_body(&lines)
            .into_iter()
            .map(Vec::into_boxed_slice)
            .collect(),
    }
}

/// Highlight changed words as in Zed's expanded hunks (`docs/legal/THIRD_PARTY.d/inline-diffs.md`).
/// Pass lines without their line breaks.
pub fn refine_change(old: &[&str], new: &[&str]) -> (Refinement, Refinement) {
    let removed = old.iter().map(|l| (LineKind::Removed, format!("-{l}")));
    let added = new.iter().map(|l| (LineKind::Added, format!("+{l}")));
    let lines: Vec<(LineKind, String)> = removed.chain(added).collect();
    let mut changed = refine_body(&lines);
    let new_side = changed.split_off(old.len());
    let refinement = |lines: Vec<Vec<Range<u32>>>| Refinement {
        lines: lines.into_iter().map(Vec::into_boxed_slice).collect(),
    };
    (refinement(changed), refinement(new_side))
}

fn refine_body(lines: &[(LineKind, String)]) -> Vec<Vec<Range<u32>>> {
    let kinds: Vec<LineKind> = lines.iter().map(|(k, _)| *k).collect();
    let mut changed: Vec<Vec<Range<u32>>> = vec![Vec::new(); lines.len()];
    for (removed, added) in change_blocks(&kinds) {
        if removed.is_empty() || added.is_empty() {
            continue;
        }
        let old = Tokens::of(lines, removed);
        let new = Tokens::of(lines, added);
        for (from, to) in line_changes(&old.text(), &new.text()) {
            old.mark(from, &mut changed);
            new.mark(to, &mut changed);
        }
    }
    changed
}

/// One token per line for the diff. An empty line represents a line break.
struct Tokens {
    /// Each token's body line and byte range in that line's text after its prefix; `None` for a break.
    tokens: Vec<Option<(usize, Range<u32>)>>,
    words: Vec<String>,
}

impl Tokens {
    fn of(lines: &[(LineKind, String)], run: Range<usize>) -> Tokens {
        let mut tokens = Vec::new();
        let mut words = Vec::new();
        for i in run {
            let (kind, text) = &lines[i];
            if *kind == LineKind::NoNewline {
                continue;
            }
            if !tokens.is_empty() {
                tokens.push(None);
                words.push(String::new());
            }
            let body = text.get(1..).unwrap_or("");
            for range in words_of(body) {
                words.push(body[range.clone()].to_owned());
                let range = offset(range.start)..offset(range.end);
                tokens.push(Some((i, range)));
            }
        }
        Tokens { tokens, words }
    }

    fn text(&self) -> Text {
        let mut text = String::new();
        for word in &self.words {
            text.push_str(word);
            text.push('\n');
        }
        Text::from(text.as_str())
    }

    fn mark(&self, range: Range<u32>, changed: &mut [Vec<Range<u32>>]) {
        for token in self
            .tokens
            .get(range.start as usize..range.end as usize)
            .unwrap_or(&[])
        {
            let Some((line, bytes)) = token else {
                continue;
            };
            let ranges = &mut changed[*line];
            match ranges.last_mut() {
                Some(last) if last.end == bytes.start => last.end = bytes.end,
                _ => ranges.push(bytes.clone()),
            }
        }
    }
}

fn align(diff: &FileDiff, hunk: &Hunk) -> Alignment {
    let kinds: Vec<LineKind> = diff.hunk_lines(hunk).map(|l| l.kind).collect();
    let mut rows = Vec::with_capacity(kinds.len());
    let mut i = 0;
    while i < kinds.len() {
        match kinds[i] {
            LineKind::Context => {
                rows.push((Some(offset(i)), Some(offset(i))));
                i += 1;
            }
            LineKind::NoNewline => i += 1,
            LineKind::Removed | LineKind::Added => {
                let removed: Vec<u32> = run(&kinds, &mut i, LineKind::Removed)
                    .filter(|&k| kinds[k] == LineKind::Removed)
                    .map(offset)
                    .collect();
                let added: Vec<u32> = run(&kinds, &mut i, LineKind::Added)
                    .filter(|&k| kinds[k] == LineKind::Added)
                    .map(offset)
                    .collect();
                for k in 0..removed.len().max(added.len()) {
                    rows.push((removed.get(k).copied(), added.get(k).copied()));
                }
            }
        }
    }
    Alignment {
        rows: rows.into_boxed_slice(),
    }
}

/// Zero-based (old, new) ranges in ascending order from imara-diff.
pub fn line_changes(a: &Text, b: &Text) -> Vec<(Range<u32>, Range<u32>)> {
    let changes = line_diff(a, b);
    let lines = |text: &Text, range: Range<usize>| {
        let start = text.line_of(range.start);
        let end = if range.end > range.start {
            text.line_of(range.end - 1) + 1
        } else {
            start
        };
        start..end
    };
    changes
        .edits()
        .iter()
        .enumerate()
        .map(|(i, edit)| (lines(a, edit.at.clone()), lines(b, changes.post_range(i))))
        .collect()
}

/// Each `@@` range is (first line, count). Body lines include the prefix and newline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RediffHunk {
    pub old: (u32, u32),
    pub new: (u32, u32),
    pub body: String,
}

/// `None` includes the entire file in one hunk.
pub fn rediff(old: &Text, new: &Text, context: Option<u32>) -> Vec<RediffHunk> {
    let changes = line_changes(old, new);
    let old_lines = old.line_count();
    let groups: Vec<&[(Range<u32>, Range<u32>)]> = match context {
        None => vec![&changes[..]],
        Some(context) => group_changes(&changes, context),
    };
    let mut hunks = Vec::with_capacity(groups.len());
    for group in groups {
        let none = (0..0, 0..0);
        let (first, last) = (group.first().unwrap_or(&none), group.last().unwrap_or(&none));
        let (old_start, old_end) = match context {
            None => (0, old_lines),
            Some(pad) => (
                first.0.start.saturating_sub(pad),
                last.0.end.saturating_add(pad).min(old_lines),
            ),
        };
        // The context around the changes is the same text on both sides.
        let new_start = first.1.start - (first.0.start - old_start);
        let new_end = last.1.end + (old_end - last.0.end);
        let mut body = String::new();
        let mut at_old = old_start;
        for (from, to) in group {
            write_lines(&mut body, old, at_old..from.start, ' ');
            write_lines(&mut body, old, from.clone(), '-');
            write_lines(&mut body, new, to.clone(), '+');
            at_old = from.end;
        }
        write_lines(&mut body, old, at_old..old_end, ' ');
        hunks.push(RediffHunk {
            old: hunk_range(old_start, old_end),
            new: hunk_range(new_start, new_end),
            body,
        });
    }
    hunks
}

/// Git merges hunks whose context lines overlap or just touch.
fn group_changes(changes: &[(Range<u32>, Range<u32>)], context: u32) -> Vec<&[(Range<u32>, Range<u32>)]> {
    let mut groups = Vec::new();
    let mut start = 0;
    for i in 1..=changes.len() {
        let split =
            i == changes.len() || changes[i].0.start - changes[i - 1].0.end > context.saturating_mul(2);
        if split {
            groups.push(&changes[start..i]);
            start = i;
        }
    }
    groups
}

/// Git numbers lines from one but names the line before an empty range.
fn hunk_range(start: u32, end: u32) -> (u32, u32) {
    let count = end - start;
    (if count == 0 { start } else { start + 1 }, count)
}

fn write_lines(out: &mut String, text: &Text, lines: Range<u32>, prefix: char) {
    for line in lines {
        let range = text.line_range(line);
        out.push(prefix);
        out.push_str(&text.slice(range.clone()).to_cow());
        if range.end < text.len() && text.rope().byte(range.end) == b'\r' {
            out.push('\r');
        }
        out.push('\n');
        if range.end >= text.len() {
            out.push_str("\\ No newline at end of file\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::diff;

    fn file(raw: &str) -> FileDiff {
        diff::parse_file(Bytes::from(raw.to_owned()))
    }

    const CHANGE: &str = "diff --git a.txt a.txt\nindex 1234567..89abcde 100644\n--- a.txt\n+++ a.txt\n@@ -1,4 +1,4 @@ fn main()\n one\n-let x = old_value;\n+let x = new_value;\n three\n four\n";

    #[test]
    fn deferred_names_keep_both_paths_of_a_rename_and_raw_path_bytes() {
        let files = name_status(b"M\0first\0R090\0old name\0new name\0A\0caf\xe9\0");
        assert_eq!(files.len(), 3);
        assert!(files.iter().all(FileDiff::is_deferred));
        assert_eq!(files[1].orig, Some(RepoPath::from("old name")));
        assert_eq!(files[1].path, RepoPath::from("new name"));
        assert_eq!(files[2].path.as_bytes(), b"caf\xe9");
    }

    #[test]
    fn a_cut_conflict_expands_to_the_same_file_as_a_staging_read() {
        let marker = "* Unmerged path a.txt\n";
        let raw = Bytes::from(format!("{marker}{CHANGE}"));
        let status = crate::parse::status_v2::parse(
            b"u UD N... 100644 100644 000000 100644 1111111 1234567 0000000 a.txt\0",
        )
        .unwrap();
        for end in marker.len()..raw.len() {
            let mut set = diff::index_diff(&raw.slice(..end), true, false);
            set.add_status(&status, false);
            assert_eq!(set.files.len(), 1);
            assert!(set.files[0].is_deferred(), "cut at {end}");
        }
        let query = FilePatch {
            source: DiffSource::Unstaged,
            path: status.entries[0].path.clone(),
            orig: None,
        };
        let opened = query
            .parse(GitOutput {
                exit: ned_proc::ExitInfo {
                    status: ned_proc::ExitStatus::Code(0),
                    ..ned_proc::ExitInfo::NOT_STARTED
                },
                stdout: raw.clone(),
                stderr: Bytes::new(),
                truncated: false,
                edit_cancelled: false,
            })
            .unwrap()
            .unwrap();
        assert_eq!(opened.hunks.len(), 1);
        assert_eq!(diff::index_diff(&raw, false, false).files, [opened]);
    }

    #[tokio::test]
    async fn a_cancelled_stream_keeps_its_batch_but_a_retry_gets_a_new_model() {
        let models = DiffModels::new(Handle::current());
        let root = Path::new("repo");
        let source = DiffSource::Query {
            args: Arc::from([OsString::from("diff")]),
            worktree: false,
        };
        let model = models.get_or_make(root, Generation(1), source.clone(), |m| {
            m.push(vec![file(CHANGE)]);
        });
        assert!(model.needs_refresh(Generation(2), true));
        // The process log signals the query before the stream drains its last batch.
        let stop = model.cancel.clone();
        stop.cancel();
        assert!(!model.progress().done);
        assert!(!model.needs_refresh(Generation(2), true));
        let retry = models.get_or_make(root, Generation(1), source, |m| m.finish(None));
        assert!(!Arc::ptr_eq(&model, &retry));
        model.finish(Some(&GitError::Cancelled));
        assert!(!model.needs_refresh(Generation(2), true));
        assert!(model.progress().failed());
        assert!(model.progress().cancelled);
        assert_eq!(model.error(), None);
        assert_eq!(model.len(), 1);
        assert!(retry.progress().succeeded);
        assert!(!retry.progress().cancelled);
    }

    #[tokio::test]
    async fn a_snapshot_model_is_not_visible_while_being_built() {
        let models = DiffModels::new(Handle::current());
        let root = Path::new("repo");
        let model = models.get_or_make(root, Generation::default(), DiffSource::Staged, |model| {
            assert!(models.models.try_lock().expect("lookups can proceed").is_empty());
            assert!(models.current(root, &DiffSource::Staged).is_none());
            model.push(vec![file(CHANGE)]);
            model.finish(None);
        });
        assert!(model.progress().done);
        assert!(model.progress().succeeded);
        assert_eq!(models.current(root, &DiffSource::Staged).unwrap().len(), 1);
        let mut newer = None;
        let winner = models.get_or_make(root, Generation(2), DiffSource::Staged, |building| {
            assert!(Arc::ptr_eq(
                &model,
                &models.current(root, &DiffSource::Staged).unwrap()
            ));
            newer = Some(models.of_set(root, Generation(3), DiffSource::Staged, &DiffSet::default()));
            building.finish(None);
        });
        assert!(Arc::ptr_eq(&winner, &newer.unwrap()));
    }

    #[test]
    fn alignment_pairs_changes_and_fills_the_shorter_side() {
        let raw = "diff --git a b\n--- a\n+++ b\n@@ -1,3 +1,4 @@\n a\n-b\n+B\n+C\n c\n";
        let f = ModelFile::new(file(raw));
        let rows = f.alignment(0).expect("a hunk");
        assert_eq!(
            rows.rows.as_ref(),
            [
                (Some(0), Some(0)),
                (Some(1), Some(2)),
                (None, Some(3)),
                (Some(4), Some(4))
            ]
        );
    }

    #[test]
    fn rediff_preserves_windows_line_endings_and_a_final_open_line() {
        let hunks = rediff(&Text::from("a\r\nb\r\nc"), &Text::from("a\r\nB\r\nc"), Some(3));
        assert_eq!(
            hunks[0].body,
            " a\r\n-b\r\n+B\r\n c\n\\ No newline at end of file\n"
        );
    }

    #[test]
    fn rediff_groups_changes_by_context() {
        let old: String = (1..=20).map(|n| format!("{n}\n")).collect();
        let new: String = (1..=20)
            .map(|n| match n {
                3 => "three\n".to_owned(),
                18 => "eighteen\n".to_owned(),
                n => format!("{n}\n"),
            })
            .collect();
        let hunks = rediff(&Text::from(old.as_str()), &Text::from(new.as_str()), Some(3));
        assert_eq!(hunks.len(), 2, "the changes are far apart");
        assert_eq!((hunks[0].old, hunks[0].new), ((1, 6), (1, 6)));
        assert_eq!(hunks[0].body, " 1\n 2\n-3\n+three\n 4\n 5\n 6\n");
        assert_eq!((hunks[1].old, hunks[1].new), ((15, 6), (15, 6)));
        let whole = rediff(&Text::from(old.as_str()), &Text::from(new.as_str()), None);
        assert_eq!(
            rediff(
                &Text::from(old.as_str()),
                &Text::from(new.as_str()),
                Some(u32::MAX)
            ),
            whole
        );
        assert_eq!(whole.len(), 1);
        assert_eq!((whole[0].old, whole[0].new), ((1, 20), (1, 20)));
        assert_eq!(whole[0].body.lines().count(), 22);
    }
}
