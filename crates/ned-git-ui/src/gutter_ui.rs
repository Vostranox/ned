// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The Git gutter compares the buffer with `HEAD` and uses the index to identify staged lines.
//! Clean the buffer for each diff. Keep the base in Git's stored form unless checkout filters
//! or encoding conversions require Git to reconstruct the work-tree text.
//! Commands must recheck the hunk the user saw before changing the file or index.
//! Marks, comparisons and writes use the same neighbouring lines to locate a hunk in the index.

use std::borrow::Cow;
use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ned_base::{
    BufferId, CancelToken, Cancelled, CpuPool, DecorId, FaceId, KeymapId, ModeId, Payload, Pos, Prio, SubId,
    TimerId, UnitId, Version, ViewId,
};
use ned_core::buffer::Buffer;
use ned_core::command::args::{ArgSpec, ArgValue, Args};
use ned_core::command::{InvokeOrigin, StaticPlace};
use ned_core::compare;
use ned_core::edit::readonly::user_range;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::hooks::HookErrors;
use ned_core::event::kinds::EventKind;
use ned_core::face::{ColorRef, FaceSpec};
use ned_core::files::encoding::{EncodeError, FileForm, as_written, decode_again, encode, verbatim_meta};
use ned_core::files::save::{self, SaveGuard};
use ned_core::files::sync::FileSync;
use ned_core::keymap::map::define_predicate;
use ned_core::keymap::transient::{self, Keep, Transient, TransientId};
use ned_core::keymap::{KeyCtx, Predicate};
use ned_core::kill::{KillEntry, kill_new};
use ned_core::mode::activate::set_minor;
use ned_core::mode::{Detect, ModeDef, ModeKind};
use ned_core::option::{Opt, OptScope, SetRequest, Source, TAB_WIDTH, opt, store};
use ned_core::prompt::{Asker, ask};
use ned_core::redisplay::view::{Blank, Whitespace, line_blanks, whitespace};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::snippet::SnippetFaces;
use ned_core::value::Handle;
use ned_core::view::Tab;
use ned_core::view::view::TRUNCATE_LINES;
use ned_core::{
    AsyncCx, BufferKind, Callback, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation,
    TaskHandle, TaskScope, Value,
};
use ned_git::blobs::{Blob, BlobCache, Entry, RuleRequest};
use ned_git::cli::{Input, Invocation as GitInvocation};
use ned_git::diff_model::{Refinement, refine_change};
use ned_git::eol::{
    Clean, EolRule, LineEnds, Route, StoredLines, buffer_form, line_breaks_changed, splice_stage,
    splice_unstage, strip_crlf,
};
use ned_git::gutter::{
    Base, Copies, GutterHunk, HunkKind, Lines, MarkChange, Shown, hunk_at, line_marks, mark_change,
};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::{Interest, RepoEvent, RepoHandle, Scopes, WriteOp};
use ned_text::{
    Assoc, ChangeLog, ChangeSet, DecorKind, DecorScope, Decoration, Eol, FringeBitmap, FringeItem,
    FringeSide, Gravity, Placement, Selection, StyledText, Text, TextMeta, VRow, VcsKind,
};
use smallvec::SmallVec;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::bytes::Bytes;

use crate::AsyncRun;
use crate::SyncRun;
use crate::diff_look::LookFaces;
use crate::process_buffer::{self, GitRun, IndexTurn};
use crate::sections;

pub const GUTTER_MODE: &str = "file-in-git";

pub const PEEK_MAP: &str = "git-hunk-preview";

const NAMESPACE: &str = "git-gutter";

const INLINE_NAMESPACE: &str = "git-gutter-inline";

const CUT: &str = "vc.hunk_cut";

/// Idle time after the last edit.
const QUIET: Duration = Duration::from_millis(50);

/// Maximum debounce delay from the first pending edit.
const LATEST: Duration = Duration::from_millis(150);

const PRIORITY: i16 = 10;

ned_core::declare_options! {
    /// Whether file buffers in a git repository have the gutter: the hunks of the lines changed against
    /// `HEAD`, live while typing, which the hunk commands move to, show inline, stage and revert, and their
    /// fringe bars unless `git.gutter_bars` is off. On by default, since the gutter keeps no git process
    /// per buffer: two short runs of git read the line-end rules of the files shown.
    pub ENABLE: bool = "git.gutter", default true, scopes GLOBAL | MODE | BUFFER, flags PERSIST, apply reconsider;
    /// Whether the gutter shows its fringe bars; without them its hunk commands work all the same, as
    /// `lsp.diagnostics_inline` shows the diagnostics `lsp.diagnostics` finds.
    pub BARS: bool = "git.gutter_bars", default true, scopes GLOBAL | MODE | BUFFER, flags PERSIST,
        apply reconsider;
}

type Hook = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

#[derive(Clone, Copy, Debug)]
struct Registered {
    peek_map: KeymapId,
    added: FaceId,
    changed: FaceId,
    removed: FaceId,
    staged_added: FaceId,
    staged_changed: FaceId,
    staged_removed: FaceId,
}

#[derive(Default)]
struct Gutter {
    /// The route epoch of the last look at the windows.
    epoch: Option<u64>,
    shown: Vec<BufferId>,
    repos: Vec<Repo>,
    timer: Option<(TimerId, Instant)>,
    inline: Vec<Inline>,
    keys: Option<TransientId>,
}

struct Repo {
    repo: RepoHandle,
    cache: BlobCache,
    listener: TaskHandle,
}

impl Drop for Repo {
    fn drop(&mut self) {
        self.listener.cancel();
    }
}

/// Hidden buffers keep their marks but stop watching the repository until shown again.
struct Tracked {
    file: PathBuf,
    attach: Attach,
    /// Held while the buffer is shown.
    interest: Option<Interest>,
    reading: Option<Reading>,
    readings: u64,
    fetching: Option<CancelToken>,
    index_moved: bool,
    rules_moved: bool,
    /// A broken filter waits for a change to the commit, index, rules or file before trying again.
    failed: Option<(Option<String>, Arc<str>)>,
    read_mtime: Option<SystemTime>,
    /// The marks can still show this version while a newer diff runs.
    diffed: Option<Version>,
    marked: Option<Text>,
    hunks: Arc<[GutterHunk]>,
    unstaged: Option<Unstaged>,
    diffed_reading: u64,
    clean: Clean,
    /// An incremental update is valid only against the marks it was computed from.
    marks_epoch: u64,
    /// Hiding the bars keeps the hunks available to commands.
    bars: bool,
    /// Buffer version, reading ID and cancellation token.
    running: Option<(Version, u64, CancelToken)>,
    /// A command owns its diff until it returns or is cancelled.
    command: Weak<(Version, u64)>,
    dirty_since: Option<Instant>,
    last_edit: Option<(Version, Instant)>,
    fixed: Option<FixedSide>,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        if let Some(token) = &self.fetching {
            token.cancel();
        }
        if let Some((.., token)) = &self.running {
            token.cancel();
        }
        if let Some(token) = self.fixed.as_ref().and_then(|side| side.rebuilding.as_ref()) {
            token.cancel();
        }
    }
}

impl Tracked {
    fn new(file: PathBuf) -> Tracked {
        Tracked {
            file,
            attach: Attach::Looking,
            interest: None,
            reading: None,
            readings: 0,
            fetching: None,
            index_moved: false,
            rules_moved: false,
            failed: None,
            read_mtime: None,
            diffed: None,
            marked: None,
            hunks: Arc::from([]),
            unstaged: None,
            diffed_reading: 0,
            clean: Clean::AsIs,
            marks_epoch: 0,
            bars: true,
            running: None,
            command: Weak::new(),
            dirty_since: None,
            last_edit: None,
            fixed: None,
        }
    }

    fn due(&self) -> Option<Instant> {
        let (_, last) = self.last_edit?;
        Some((last + QUIET).min(self.dirty_since? + LATEST))
    }

    fn usable_base(&self) -> Option<&Arc<Base>> {
        self.reading.as_ref()?.base.as_ref().ok()
    }

    fn shows(&self, version: Version) -> bool {
        self.diffed == Some(version) && self.reading.as_ref().is_some_and(|r| r.id == self.diffed_reading)
    }

    fn diffing(&self, version: Version, reading: u64) -> bool {
        self.running
            .as_ref()
            .is_some_and(|(v, id, _)| (*v, *id) == (version, reading))
    }

    fn command_diff(&self, version: Version, reading: u64) -> Option<Rc<(Version, u64)>> {
        self.command.upgrade().filter(|key| **key == (version, reading))
    }

    fn needs_diff(&self, version: Version) -> bool {
        self.reading.as_ref().is_some_and(|r| {
            r.base.is_ok()
                && !self.shows(version)
                && !self.diffing(version, r.id)
                && self.command_diff(version, r.id).is_none()
        })
    }

    /// A cancelled command can leave the same buffer version waiting for marks.
    fn next_diff(&mut self, version: Version, now: Instant) -> Option<Instant> {
        if !self.needs_diff(version) {
            return None;
        }
        if self.last_edit.is_none_or(|(v, _)| v != version) {
            self.dirty_since.get_or_insert(now);
            self.last_edit = Some((version, now));
        }
        self.due()
    }
}

/// Install `HEAD`, the index copy and their line-end rule together.
#[derive(Clone)]
struct Reading {
    /// Marks and comparison copies can come from different reads at the same buffer version.
    id: u64,
    /// The commit (`None` before the first commit).
    head: Option<String>,
    found: Found,
    rule: EolRule,
    form: Form,
    base: Result<Arc<Base>, NoBase>,
    index: IndexCopy,
}

impl Reading {
    /// For paths absent from `HEAD`, an index change can also change the base.
    fn at_head(&self) -> bool {
        matches!(self.found, Found::Blob(_))
    }

    fn index_copies(&self) -> Option<&Arc<Copies>> {
        match &self.index {
            IndexCopy::Other { copies, .. } => Some(copies),
            IndexCopy::AsBase => None,
        }
    }

    /// A different commit can still yield the same diff.
    fn same(&self, other: &Reading) -> bool {
        self.found == other.found
            && self.form == other.form
            && self.rule == other.rule
            && self.index.same(&other.index)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Form {
    route: Route,
    /// With `working-tree-encoding`, Git stores UTF-8 regardless of the buffer's encoding.
    decode: FileForm,
    /// Never diff or stage a raw view or text decoded differently from Git.
    misread: Option<&'static str>,
}

impl Form {
    fn of(rule: &EolRule, file: FileState) -> Form {
        let encoded = rule.route == Route::Stored && rule.worktree_encoding.is_some();
        let decode = if encoded { FileForm::default() } else { file.form };
        let misread = if file.raw {
            Some("The buffer shows the bytes of the file raw")
        } else if encoded && !rule.reads_as(&file.disk) {
            // UTF-16 without a byte-order mark can pass as UTF-8 with embedded NULs.
            Some("Git may read the file in another encoding than the buffer")
        } else {
            None
        };
        Form {
            route: rule.route,
            decode,
            misread,
        }
    }
}

#[derive(Clone)]
struct Unstaged {
    lines: Arc<[Range<u32>]>,
    hunks: Arc<[GutterHunk]>,
}

#[derive(Clone, Copy, Debug)]
struct FileState {
    form: FileForm,
    raw: bool,
    mtime: Option<SystemTime>,
    /// How the file was last read or written, whatever is chosen for the next save.
    disk: TextMeta,
}

impl FileState {
    fn of(buffer: &Buffer) -> FileState {
        let sync = buffer.ext.get::<FileSync>();
        FileState {
            form: buffer.form(),
            raw: sync.is_some_and(FileSync::is_raw),
            mtime: buffer.file.as_ref().and_then(|f| f.stat.as_ref()?.mtime),
            disk: sync.map_or(*buffer.meta(), FileSync::disk_meta),
        }
    }
}

#[derive(Clone)]
enum IndexCopy {
    /// A missing or undecodable index copy also counts as having no staged lines.
    AsBase,
    Other {
        oid: Arc<str>,
        copies: Arc<Copies>,
    },
}

impl IndexCopy {
    fn same(&self, other: &IndexCopy) -> bool {
        match (self, other) {
            (IndexCopy::AsBase, IndexCopy::AsBase) => true,
            (IndexCopy::Other { oid: a, .. }, IndexCopy::Other { oid: b, .. }) => a == b,
            _ => false,
        }
    }
}

/// The private comparison buffer uses the working buffer's line endings when Git normalises them.
struct FixedSide {
    buffer: BufferId,
    of: FixedOf,
    reading: u64,
    clean: Clean,
    rebuilding: Option<CancelToken>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FixedOf {
    Head,
    Index,
}

enum Attach {
    Looking,
    /// `path` is relative to the worktree. `name` is Git's spelling of it.
    Repo {
        repo: RepoHandle,
        path: PathBuf,
        name: RepoPath,
    },
    Outside,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Found {
    Blob(Arc<str>),
    /// Nothing at `HEAD`, but the index has the file: all of it is added.
    Added,
    Untracked,
}

#[derive(Clone, Debug)]
enum NoBase {
    Untracked,
    Undecodable(Arc<str>),
}

impl NoBase {
    fn error(&self) -> CmdError {
        match self {
            NoBase::Untracked => CmdError::user("Git does not track this file"),
            NoBase::Undecodable(why) => CmdError::user(why.to_string()),
        }
    }
}

/// The first mark of a hunk (the decoration's data), which tells scripts where each hunk starts.
struct HunkStart;

struct Inline {
    view: ViewId,
    buffer: BufferId,
    version: Version,
    /// A commit can invalidate a preview without changing the buffer version.
    base: Arc<Base>,
    marks_epoch: u64,
    clean: Clean,
    /// Only a preview of all hunks survives point leaving the hunk.
    all: bool,
    /// Removed lines were drawn before the buffer's language was ready.
    needs_syntax: bool,
    /// Background recolouring lasts at most as long as this preview.
    recolour: Option<CancelToken>,
    hunks: Vec<Expanded>,
}

impl Drop for Inline {
    fn drop(&mut self) {
        if let Some(token) = &self.recolour {
            token.cancel();
        }
    }
}

impl Inline {
    fn covering(&self, line: u32, count: u32) -> Option<usize> {
        self.hunks.iter().position(|e| e.hunk.covers(line, count))
    }

    fn decoration_ids(&self) -> impl Iterator<Item = DecorId> + '_ {
        self.hunks.iter().flat_map(|e| e.decorations.iter().copied())
    }
}

struct Expanded {
    hunk: GutterHunk,
    /// Index of the first visible removed line within the hunk.
    offset: u32,
    /// Whether some of its removed lines are not drawn.
    cut: bool,
    above: u32,
    decorations: SmallVec<[DecorId; 4]>,
}

fn step(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let epoch = ed.route().load();
    if ed.ext.get::<Gutter>().is_none_or(|g| g.epoch != Some(epoch)) {
        sweep(cx, epoch);
    }
    watch_edits(cx);
    follow_inline(cx);
}

fn reconsider(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    if let Some(gutter) = cx.editor().ext.get_mut::<Gutter>() {
        gutter.epoch = None;
    }
    Ok(Value::Nil)
}

fn shown_buffers(ed: &Editor) -> SmallVec<[(BufferId, ViewId); 8]> {
    let mut shown: SmallVec<[(BufferId, ViewId); 8]> = SmallVec::new();
    let windows = ed
        .frames
        .iter()
        .filter_map(|(_, f)| f.tab())
        .flat_map(Tab::windows);
    for view in windows {
        if let Some(v) = ed.views.get(view)
            && !shown.iter().any(|(b, _)| *b == v.buffer)
        {
            shown.push((v.buffer, view));
        }
    }
    shown
}

/// Use the visited path so learning the canonical path later does not trigger another attachment.
fn file_of(ed: &Editor, b: BufferId) -> Option<PathBuf> {
    let buffer = ed.buffers.get(b)?;
    if buffer.kind != BufferKind::File {
        return None;
    }
    Some(buffer.file.as_ref()?.path.clone())
}

fn sweep(cx: &mut Cx<'_>, epoch: u64) {
    let ed = cx.editor();
    let shown = shown_buffers(ed);
    let gutter = ed.ext.get_or_default::<Gutter>();
    gutter.epoch = Some(epoch);
    let before = std::mem::take(&mut gutter.shown);
    let mut now_shown = Vec::new();
    for &(b, view) in &shown {
        let ed = cx.editor();
        let wanted = file_of(ed, b).filter(|_| opt(ed, ENABLE, b, view));
        let bars = opt(ed, BARS, b, view);
        let current = ed
            .buffers
            .get(b)
            .and_then(|buffer| buffer.ext.get::<Tracked>())
            .map(|t| t.file.clone());
        match (wanted, current) {
            (Some(file), Some(attached)) if file == attached => now_shown.push(b),
            (Some(file), _) => {
                detach(cx, b);
                start_attach(cx, b, file);
                now_shown.push(b);
            }
            (None, Some(_)) => detach(cx, b),
            (None, None) => {}
        }
        set_bars(cx, b, bars);
    }
    let ed = cx.editor();
    for &b in &before {
        if !now_shown.contains(&b)
            && let Some(t) = tracked_mut(ed, b)
        {
            t.interest = None;
            // Hidden buffers miss index and rule changes.
            t.index_moved = true;
            t.rules_moved = true;
        }
    }
    ed.ext.get_or_default::<Gutter>().shown = now_shown.clone();
    for b in now_shown {
        show(cx, b);
    }
    drop_unused_repos(cx.editor());
}

/// Subscribe before taking interest, which can refresh `HEAD` immediately.
fn show(cx: &mut Cx<'_>, b: BufferId) {
    let Some(repo) = repo_of_buffer(cx.editor(), b) else {
        return;
    };
    ensure_repo(cx, &repo);
    if let Some(t) = tracked_mut(cx.editor(), b)
        && t.interest.is_none()
    {
        t.interest = Some(repo.interest(Scopes::HEAD));
        t.failed = None;
    }
    refresh_base(cx, b, Moved::default());
}

/// Pending lookups may still need a repository's `cat-file` process. Wait before dropping it.
fn drop_unused_repos(ed: &mut Editor) {
    let Some(gutter) = ed.ext.get::<Gutter>() else {
        return;
    };
    let mut used: SmallVec<[RepoHandle; 4]> = SmallVec::new();
    for &b in &gutter.shown {
        match ed
            .buffers
            .get(b)
            .and_then(|buffer| buffer.ext.get::<Tracked>())
            .map(|t| &t.attach)
        {
            Some(Attach::Repo { repo, .. }) => used.push(repo.clone()),
            Some(Attach::Looking) => return,
            Some(Attach::Outside) | None => {}
        }
    }
    if let Some(gutter) = ed.ext.get_mut::<Gutter>() {
        gutter.repos.retain(|r| used.iter().any(|u| u.same(&r.repo)));
    }
}

fn detach(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let Some(t) = buffer.ext.remove::<Tracked>() else {
        return;
    };
    clear_marks(ed, b);
    // No future gutter update can release a comparison waiting for a rebuild.
    if let Some(side) = &t.fixed {
        compare::session::release(cx, side.buffer);
    }
    set_mode(cx, b, false);
}

fn start_attach(cx: &mut Cx<'_>, b: BufferId, file: PathBuf) {
    let ed = cx.editor();
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    buffer.ext.insert(Tracked::new(file.clone()));
    cx.spawn(TaskScope::Detached, "vc gutter attach", move |core| {
        Box::pin(async move {
            let source = sections::worktree_file(&core, file.clone()).await.ok().flatten();
            let _ = core.update(|cx| attached(cx, b, &file, source));
        })
    });
}

fn attached(cx: &mut Cx<'_>, b: BufferId, file: &Path, source: Option<sections::WorktreeFile>) {
    let ed = cx.editor();
    let Some(t) = tracked_mut(ed, b).filter(|t| t.file == file) else {
        return;
    };
    let Some(sections::WorktreeFile {
        repo,
        relative: path,
        name,
        ..
    }) = source
    else {
        t.attach = Attach::Outside;
        drop_unused_repos(ed);
        return;
    };
    t.attach = Attach::Repo { repo, path, name };
    set_mode(cx, b, true);
    if cx
        .editor()
        .ext
        .get::<Gutter>()
        .is_some_and(|g| g.shown.contains(&b))
    {
        show(cx, b);
    }
    drop_unused_repos(cx.editor());
}

fn set_mode(cx: &mut Cx<'_>, b: BufferId, on: bool) {
    if let Some(mode) = ned_core::mode::named(cx.editor(), GUTTER_MODE) {
        let _ = set_minor(cx, b, mode, on, HookErrors::Report);
    }
}

/// Changing major mode clears minor modes, even if the gutter is already attached.
fn major_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first()
        && tracked(cx.editor(), *b).is_some_and(|t| matches!(t.attach, Attach::Repo { .. }))
    {
        set_mode(cx, *b, true);
    }
    Ok(Value::Nil)
}

fn ensure_repo(cx: &mut Cx<'_>, repo: &RepoHandle) {
    let known = cx
        .editor()
        .ext
        .get::<Gutter>()
        .is_some_and(|g| g.repos.iter().any(|r| r.repo.same(repo)));
    if known {
        return;
    }
    let (followed, events) = (repo.clone(), repo.subscribe());
    let listener = cx.spawn(TaskScope::Detached, "vc gutter head", move |core| {
        Box::pin(follow_head(core, followed, events))
    });
    let entry = Repo {
        repo: repo.clone(),
        cache: BlobCache::shared(repo),
        listener,
    };
    cx.editor().ext.get_or_default::<Gutter>().repos.push(entry);
}

/// Without paths in file events, only the top-level `.gitattributes` is watched.
async fn follow_head(core: AsyncCx, repo: RepoHandle, mut events: broadcast::Receiver<RepoEvent>) {
    const INDEX: Scopes = Scopes::STATUS.union(Scopes::STAGED);
    loop {
        let event = events.recv().await;
        let trust_changed = matches!(event, Ok(RepoEvent::TrustChanged));
        let moved = match event {
            Ok(RepoEvent::Snapshot { scopes, .. }) if scopes.intersects(Scopes::HEAD.union(INDEX)) => Moved {
                index: scopes.intersects(INDEX),
                rules: false,
            },
            Ok(RepoEvent::IndexChanged | RepoEvent::TrustChanged) => Moved {
                index: true,
                rules: trust_changed,
            },
            Ok(RepoEvent::RulesChanged) => Moved {
                index: false,
                rules: true,
            },
            Ok(_) => continue,
            Err(RecvError::Lagged(_)) => Moved {
                index: true,
                rules: true,
            },
            Err(RecvError::Closed) => return,
        };
        let done = core.update(|cx| {
            let ed = cx.editor();
            let shown = ed
                .ext
                .get::<Gutter>()
                .map(|g| g.shown.clone())
                .unwrap_or_default();
            for b in shown {
                if repo_of_buffer(cx.editor(), b).is_some_and(|r| r.same(&repo)) {
                    if trust_changed && let Some(t) = tracked_mut(cx.editor(), b) {
                        // Both copies may have used a filter, or been refused without it.
                        if let Some(token) = t.fetching.take() {
                            token.cancel();
                        }
                        t.failed = None;
                        t.reading = None;
                    }
                    refresh_base(cx, b, moved);
                }
            }
        });
        if done.is_err() {
            return;
        }
    }
}

fn repo_of_buffer(ed: &Editor, b: BufferId) -> Option<RepoHandle> {
    match &tracked(ed, b)?.attach {
        Attach::Repo { repo, .. } => Some(repo.clone()),
        Attach::Looking | Attach::Outside => None,
    }
}

fn cache_of(ed: &Editor, repo: &RepoHandle) -> Option<BlobCache> {
    ed.ext
        .get::<Gutter>()?
        .repos
        .iter()
        .find(|r| r.repo.same(repo))
        .map(|r| r.cache.clone())
}

#[derive(Clone, Copy, Debug, Default)]
struct Moved {
    index: bool,
    rules: bool,
}

/// Keep the existing marks during a read. A pending read or `HEAD` refresh calls back here.
fn refresh_base(cx: &mut Cx<'_>, b: BufferId, moved: Moved) {
    let ed = cx.editor();
    let Some(file) = ed.buffers.get(b).map(FileState::of) else {
        return;
    };
    let Some(t) = tracked_mut(ed, b) else {
        return;
    };
    t.index_moved |= moved.index;
    t.rules_moved |= moved.rules;
    let Attach::Repo { repo, path, .. } = &t.attach else {
        return;
    };
    if t.interest.is_none() {
        return;
    }
    let snapshot = repo.snapshot();
    if t.fetching.is_some() || snapshot.stale.contains(Scopes::HEAD) {
        return;
    }
    let head = snapshot.head.oid.clone();
    let known = t.reading.as_ref().filter(|r| r.form == Form::of(&r.rule, file));
    let current = known.is_some_and(|r| r.head == head && (r.at_head() || !t.index_moved));
    let failed = t.failed.as_ref().is_some_and(|(failed, _)| *failed == head);
    if (current || failed) && !t.index_moved && !t.rules_moved {
        return;
    }
    let known = known.cloned();
    let (repo, path) = (repo.clone(), path.clone());
    let Some(cache) = cache_of(ed, &repo) else {
        return;
    };
    let Some(t) = tracked_mut(ed, b) else {
        return;
    };
    let rule = match &known {
        Some(known) if !t.rules_moved => Ok(RuleSource::Known(known.rule.clone())),
        _ => cache.ask_rule(&path).map(RuleSource::Read),
    };
    let cancel = CancelToken::detached();
    // A save or touch can arrive before the read reports an error.
    t.read_mtime = file.mtime;
    t.fetching = Some(cancel.clone());
    let read = ReadBase {
        cache,
        path,
        head: head.clone(),
        file,
        known,
        current,
        index_moved: std::mem::take(&mut t.index_moved),
        cancel: cancel.clone(),
    };
    t.rules_moved = false;
    let cpu = cx.services().cpu.clone();
    cx.spawn(TaskScope::Detached, "vc gutter base", move |core| {
        Box::pin(async move {
            let read = match rule {
                Ok(rule) => read.run(rule, &cpu).await,
                Err(err) => Err(read.unreadable("", &err)),
            };
            let _ = core.update(|cx| {
                // The same buffer may already have a new gutter for a different file, or another encoding.
                if !cancel.is_cancelled() {
                    fetched(cx, b, read, head);
                }
            });
        })
    });
}

enum RuleSource {
    Known(EolRule),
    Read(RuleRequest),
}

struct ReadBase {
    cache: BlobCache,
    path: PathBuf,
    head: Option<String>,
    file: FileState,
    known: Option<Reading>,
    current: bool,
    index_moved: bool,
    cancel: CancelToken,
}

impl ReadBase {
    /// The rule determines how to read both copies. Automatic line endings also depend on the index.
    async fn run(self, rule: RuleSource, cpu: &CpuPool) -> Result<Reading, Arc<str>> {
        let rule = match rule {
            RuleSource::Known(rule) => rule,
            RuleSource::Read(asked) => asked
                .read(&self.cancel)
                .await
                .map_err(|err| self.unreadable("", &err))?,
        };
        let form = Form::of(&rule, self.file);
        let known = self.known.as_ref().filter(|known| known.form == form);
        if let Some(known) = known
            && self.current
            && !self.index_moved
        {
            let index_has_crlf = known.rule.index_has_crlf;
            if known.rule
                == (EolRule {
                    index_has_crlf,
                    ..rule.clone()
                })
            {
                return Ok(known.clone());
            }
        }
        let (found, base) = match known {
            Some(known) if self.current => (known.found.clone(), known.base.clone()),
            known => self.base(form, known, cpu).await?,
        };
        let index = self
            .index(form, &found, &base, known.map(|known| &known.index), cpu)
            .await
            .map_err(|err| self.unreadable(" in the index", &err))?;
        let judged = rule.line_ends == LineEnds::Auto && form.route == Route::Stored;
        let index_has_crlf = judged
            && found != Found::Untracked
            && self
                .cache
                .index_has_crlf(&self.path, self.cancel.clone())
                .await
                .map_err(|err| self.unreadable(" in the index", &err))?;
        Ok(Reading {
            id: 0,
            head: self.head.clone(),
            found,
            rule: EolRule {
                index_has_crlf,
                ..rule
            },
            form,
            base,
            index,
        })
    }

    fn unreadable(&self, place: &str, err: &ned_git::GitError) -> Arc<str> {
        Arc::from(format!(
            "The git gutter cannot read {}{place}: {err}",
            self.path.display()
        ))
    }

    /// An added file has an empty base. An untracked file has none.
    async fn base(
        &self,
        form: Form,
        known: Option<&Reading>,
        cpu: &CpuPool,
    ) -> Result<(Found, Result<Arc<Base>, NoBase>), Arc<str>> {
        let unreadable = |err| self.unreadable("", &err);
        let blob = match &self.head {
            Some(head) => read_blob(&self.cache, form.route, head, &self.path, &self.cancel)
                .await
                .map_err(unreadable)?,
            None => None,
        };
        let (found, bytes) = match blob {
            Some(blob) => (Found::Blob(blob.oid), blob.data),
            None => {
                let entry = self.cache.entry(":", &self.path, self.cancel.clone());
                let in_index = entry.await.map_err(unreadable)?.is_some();
                let found = if in_index { Found::Added } else { Found::Untracked };
                (found, Bytes::new())
            }
        };
        if let Some(known) = known
            && known.found == found
        {
            return Ok((found, known.base.clone()));
        }
        if found == Found::Untracked {
            return Ok((found, Err(NoBase::Untracked)));
        }
        if let Some(why) = form.misread {
            return Ok((found, Err(NoBase::Undecodable(Arc::from(why)))));
        }
        let base = cpu
            .run(Prio::Background, self.cancel.clone(), move |_| {
                prepare(&bytes, form.decode).map(Arc::new)
            })
            .await
            .map_err(|_| Arc::from("Git gutter base read cancelled"))?;
        Ok((found, base))
    }

    /// Most index changes leave this entry alone. Check its ID before running a checkout filter.
    async fn index(
        &self,
        form: Form,
        found: &Found,
        base: &Result<Arc<Base>, NoBase>,
        known: Option<&IndexCopy>,
        cpu: &CpuPool,
    ) -> Result<IndexCopy, ned_git::GitError> {
        let entry = match found {
            Found::Untracked => None,
            Found::Blob(_) | Found::Added => self.cache.entry(":", &self.path, self.cancel.clone()).await?,
        };
        let is_base = |oid: &Arc<str>| matches!(found, Found::Blob(base) if base == oid);
        let (Some(entry), Ok(head)) = (entry.filter(|entry| !is_base(&entry.oid)), base) else {
            return Ok(IndexCopy::AsBase);
        };
        if let Some(IndexCopy::Other { oid, copies }) = known
            && *oid == entry.oid
        {
            let copies = if Arc::ptr_eq(copies.head(), head) {
                Arc::clone(copies)
            } else {
                Arc::new(Copies::new(Arc::clone(head), Arc::clone(copies.index())))
            };
            return Ok(IndexCopy::Other {
                oid: entry.oid,
                copies,
            });
        }
        // The index can change between the entry and blob reads. Its event triggers another read.
        let blob = read_blob(&self.cache, form.route, ":", &self.path, &self.cancel).await?;
        let Some(blob) = blob.filter(|blob| !is_base(&blob.oid)) else {
            return Ok(IndexCopy::AsBase);
        };
        let prepared = cpu
            .run(Prio::Background, self.cancel.clone(), move |_| {
                prepare(&blob.data, form.decode).ok()
            })
            .await;
        Ok(match prepared {
            Ok(Some(copy)) => IndexCopy::Other {
                oid: blob.oid,
                copies: Arc::new(Copies::new(Arc::clone(head), Arc::new(copy))),
            },
            Ok(None) | Err(_) => IndexCopy::AsBase,
        })
    }
}

/// `:` selects the index copy.
async fn read_blob(
    cache: &BlobCache,
    route: Route,
    rev: &str,
    path: &Path,
    cancel: &CancelToken,
) -> Result<Option<Blob>, ned_git::GitError> {
    match route {
        Route::Stored => cache.stored_blob(rev, path, cancel.clone()).await,
        Route::Checkout => cache.blob(rev, path, cancel.clone()).await,
    }
}

fn prepare(bytes: &[u8], form: FileForm) -> Result<Base, NoBase> {
    let (text, meta) = decode_again(bytes, form)
        .map_err(|why| NoBase::Undecodable(Arc::from(format!("The file at HEAD is {why}"))))?;
    Ok(Base::decoded(&text, verbatim_meta(&text, meta).eol))
}

/// Log background failures in Messages to leave the echo area free for commands.
fn fetched(cx: &mut Cx<'_>, b: BufferId, read: Result<Reading, Arc<str>>, asked: Option<String>) {
    let ed = cx.editor();
    let file = ed.buffers.get(b).map(FileState::of);
    let Some(t) = tracked_mut(ed, b) else {
        return;
    };
    t.fetching = None;
    let previous_failure = t.failed.take();
    let mut installed = false;
    match read {
        Err(why) => {
            // A previous commit's hunks must not survive an unavailable replacement.
            t.failed = Some((asked, Arc::clone(&why)));
            t.reading = None;
            installed = true;
            // Each index change retries the read, even while the same filter is blocked.
            if previous_failure.is_none_or(|(_, last)| last != why) {
                ed.messages.push(why);
            }
        }
        // An encoding change during the read invalidates both copies.
        Ok(new) if file.is_none_or(|file| Form::of(&new.rule, file) != new.form) => {
            t.index_moved = true;
            t.rules_moved = true;
        }
        Ok(new) => match &mut t.reading {
            Some(old) if old.same(&new) => old.head = new.head,
            old => {
                t.readings += 1;
                *old = Some(Reading {
                    id: t.readings,
                    ..new
                });
                installed = true;
            }
        },
    }
    if installed {
        if tracked(ed, b).and_then(Tracked::usable_base).is_some() {
            start_diff(cx, b);
        } else {
            clear_marks(ed, b);
        }
    }
    // The commit, the index or a rule may have moved meanwhile.
    refresh_base(cx, b, Moved::default());
}

/// Checking versions also catches edits made just before a buffer was hidden.
fn watch_edits(cx: &mut Cx<'_>) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(gutter) = ed.ext.get::<Gutter>() else {
        return;
    };
    let mut due: Option<Instant> = None;
    let mut reread: SmallVec<[BufferId; 2]> = SmallVec::new();
    for &b in &gutter.shown {
        let Some(buffer) = ed.buffers.get_mut(b) else {
            continue;
        };
        let (version, file) = (buffer.version(), FileState::of(buffer));
        let Some(t) = buffer.ext.get_mut::<Tracked>() else {
            continue;
        };
        // A touch changes the stat without changing the buffer version.
        let retry = t.failed.is_some() && t.fetching.is_none() && t.read_mtime != file.mtime;
        // A change of decoder invalidates both blobs, including a read in flight.
        if retry
            || t.reading
                .as_ref()
                .is_some_and(|r| Form::of(&r.rule, file) != r.form)
        {
            t.reading = None;
            t.failed = None;
            if let Some(token) = t.fetching.take() {
                token.cancel();
            }
            reread.push(b);
            continue;
        }
        if let Some(at) = t.next_diff(version, now) {
            due = Some(due.map_or(at, |d| d.min(at)));
        }
    }
    if let Some(at) = due {
        arm(ed, at);
    }
    for b in reread {
        clear_marks(cx.editor(), b);
        refresh_base(cx, b, Moved::default());
    }
}

fn arm(ed: &mut Editor, at: Instant) {
    let armed = ed.ext.get::<Gutter>().and_then(|g| g.timer);
    if let Some((id, when)) = armed {
        if when == at {
            return;
        }
        ed.timers.cancel(id);
    }
    let id = ed.timers.add(at, None, Callback::Rust(Rc::new(fire)));
    ed.ext.get_or_default::<Gutter>().timer = Some((id, at));
}

fn fire(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(gutter) = ed.ext.get_mut::<Gutter>() else {
        return Ok(Value::Nil);
    };
    gutter.timer = None;
    let shown = gutter.shown.clone();
    let mut later: Option<Instant> = None;
    for b in shown {
        let Some(at) = tracked(cx.editor(), b).and_then(Tracked::due) else {
            continue;
        };
        if at <= now {
            start_diff(cx, b);
        } else {
            later = Some(later.map_or(at, |l| l.min(at)));
        }
    }
    if let Some(at) = later {
        arm(cx.editor(), at);
    }
    Ok(Value::Nil)
}

struct DiffJob {
    text: Text,
    version: Version,
    meta: TextMeta,
    rule: EolRule,
    reading: u64,
    base: Arc<Base>,
    index: Option<Arc<Copies>>,
    shown: Option<ShownMarks>,
    epoch: u64,
    bars: bool,
    faces: Registered,
}

struct ShownMarks {
    text: Text,
    version: Version,
    hunks: Arc<[GutterHunk]>,
    unstaged: Option<Unstaged>,
    log: ChangeLog,
}

struct DiffDone {
    text: Text,
    version: Version,
    reading: u64,
    clean: Clean,
    hunks: Vec<GutterHunk>,
    unstaged: Option<Unstaged>,
    update: Option<MarkUpdate>,
    epoch: u64,
}

/// A `None` span replaces all marks.
struct MarkUpdate {
    span: Option<Range<Pos>>,
    decorations: Vec<Decoration>,
}

impl DiffJob {
    fn of(ed: &mut Editor, b: BufferId, running: Option<&CancelToken>) -> Option<DiffJob> {
        let faces = ed.ext.get::<Registered>().copied()?;
        let buffer = ed.buffers.get_mut(b)?;
        let (text, version, meta) = (buffer.text().clone(), buffer.version(), *buffer.meta());
        let log = buffer.changes().clone();
        let t = buffer.ext.get_mut::<Tracked>()?;
        t.dirty_since = None;
        t.last_edit = None;
        if running.is_some() && !t.needs_diff(version) {
            return None;
        }
        let reading = t.reading.as_ref()?;
        let base = Arc::clone(reading.base.as_ref().ok()?);
        let index = reading.index_copies().cloned();
        let (rule, reading) = (reading.rule.clone(), reading.id);
        if let Some(token) = running
            && let Some((.., older)) = t.running.replace((version, reading, token.clone()))
        {
            older.cancel();
        }
        let shown = t.marked.clone().zip(t.diffed).map(|(text, version)| ShownMarks {
            text,
            version,
            hunks: Arc::clone(&t.hunks),
            unstaged: t.unstaged.clone(),
            log,
        });
        Some(DiffJob {
            text,
            version,
            meta,
            rule,
            reading,
            base,
            index,
            shown: shown.filter(|_| t.bars),
            epoch: t.marks_epoch,
            bars: t.bars,
            faces,
        })
    }

    fn run(self, cancel: &CancelToken) -> Result<DiffDone, Cancelled> {
        // Both diffs compare one cleaned text.
        let clean = Clean::of(&self.rule, &self.text, &self.meta);
        let hunks = self.base.diff_within_as(&self.text, clean, cancel)?;
        let unstaged = match &self.index {
            Some(copies) => {
                let against = copies.index().diff_within_as(&self.text, clean, cancel)?;
                let lines = copies.unstaged_lines(&hunks, &self.text, clean, &against);
                cancel.check()?;
                Some(Unstaged {
                    lines: Arc::from(lines),
                    hunks: Arc::from(against),
                })
            }
            None => None,
        };
        let lines = unstaged.as_ref().map(|unstaged| &*unstaged.lines);
        let edits = self.shown.as_ref().and_then(|s| s.log.since(s.version));
        let shown = self.shown.as_ref().zip(edits.as_ref()).map(|(s, edits)| Shown {
            text: &s.text,
            hunks: &s.hunks,
            unstaged: s.unstaged.as_ref().map(|unstaged| &*unstaged.lines),
            edits,
        });
        let update = self
            .bars
            .then(|| mark_change(shown, &self.text, &hunks, lines))
            .flatten()
            .map(|c| MarkUpdate::of(&self.text, &hunks, lines, c, &self.faces));
        Ok(DiffDone {
            text: self.text,
            version: self.version,
            reading: self.reading,
            clean,
            hunks,
            unstaged,
            update,
            epoch: self.epoch,
        })
    }
}

impl MarkUpdate {
    fn of(
        text: &Text,
        hunks: &[GutterHunk],
        unstaged: Option<&[Range<u32>]>,
        change: MarkChange,
        faces: &Registered,
    ) -> MarkUpdate {
        let change = whole_last_line(change, text, hunks, unstaged);
        let start: Payload = Arc::new(HunkStart);
        let past_end = removed_past_end(text, hunks);
        let last = change.marks.len().saturating_sub(1);
        let decorations = change
            .marks
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let (kind, face) = match (m.kind, m.staged) {
                    (HunkKind::Added, false) => (VcsKind::Added, faces.added),
                    (HunkKind::Changed, false) => (VcsKind::Changed, faces.changed),
                    (HunkKind::Removed, false) => (VcsKind::Deleted, faces.removed),
                    (HunkKind::Added, true) => (VcsKind::Added, faces.staged_added),
                    (HunkKind::Changed, true) => (VcsKind::Changed, faces.staged_changed),
                    (HunkKind::Removed, true) => (VcsKind::Deleted, faces.staged_removed),
                };
                // The last mark for a deletion at EOF goes below the final line.
                let at = if past_end && i == last && m.line + 1 == text.line_count() {
                    text.len()
                } else {
                    line_start(text, m.line)
                };
                mark(at, kind, face, m.start.then(|| Arc::clone(&start)))
            })
            .collect();
        MarkUpdate {
            span: change.lines.map(|lines| span_of(text, lines)),
            decorations,
        }
    }
}

/// The final line can have both its own mark and a deletion below it. Replacing the span
/// removes both, even when only one changed.
fn whole_last_line(
    change: MarkChange,
    text: &Text,
    hunks: &[GutterHunk],
    unstaged: Option<&[Range<u32>]>,
) -> MarkChange {
    let count = text.line_count();
    match change.lines {
        Some(lines) if lines.end >= count => {
            let first = lines.start.min(count.saturating_sub(1));
            MarkChange {
                lines: Some(first..lines.end),
                marks: line_marks(hunks, unstaged, count)
                    .filter(|m| m.line >= first)
                    .collect(),
            }
        }
        _ => change,
    }
}

fn removed_past_end(text: &Text, hunks: &[GutterHunk]) -> bool {
    let count = text.line_count();
    hunks
        .last()
        .is_some_and(|h| h.kind == HunkKind::Removed && count > 0 && h.lines.start >= count)
}

fn line_start(text: &Text, line: u32) -> Pos {
    let rope = text.rope();
    if (line as usize) < rope.len_lines() {
        rope.line_to_byte(line as usize)
    } else {
        text.len()
    }
}

/// Stop at the line break to leave the next line's mark intact.
fn span_of(text: &Text, lines: Range<u32>) -> Range<Pos> {
    let start = line_start(text, lines.start);
    let end = if lines.end < text.line_count() {
        line_start(text, lines.end) - 1
    } else {
        text.len()
    };
    start..end.max(start)
}

fn start_diff(cx: &mut Cx<'_>, b: BufferId) {
    let token = CancelToken::detached();
    let Some(job) = DiffJob::of(cx.editor(), b, Some(&token)) else {
        return;
    };
    let cpu = cx.services().cpu.clone();
    cx.spawn(TaskScope::Detached, "vc gutter diff", move |core| {
        Box::pin(async move {
            if let Ok(Ok(done)) = cpu.run(Prio::Interactive, token, move |tok| job.run(tok)).await {
                let _ = core.update(|cx| show_diff(cx, b, done));
            }
        })
    });
}

fn show_diff(cx: &mut Cx<'_>, b: BufferId, done: DiffDone) {
    let ed = cx.editor();
    let Some(faces) = ed.ext.get::<Registered>().copied() else {
        return;
    };
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let current = buffer.version();
    let Some(t) = buffer.ext.get_mut::<Tracked>() else {
        return;
    };
    if t.diffing(done.version, done.reading) {
        t.running = None;
    }
    let reading = t.reading.as_ref().filter(|r| r.base.is_ok()).map(|r| r.id);
    if reading != Some(done.reading) || current != done.version || t.shows(current) {
        return;
    }
    let update = if !t.bars {
        None
    } else if t.marks_epoch == done.epoch {
        done.update
    } else {
        let unstaged = done.unstaged.as_ref().map(|unstaged| &*unstaged.lines);
        mark_change(None, &done.text, &done.hunks, unstaged)
            .map(|c| MarkUpdate::of(&done.text, &done.hunks, unstaged, c, &faces))
    };
    t.diffed = Some(done.version);
    t.diffed_reading = done.reading;
    t.clean = done.clean;
    t.dirty_since = None;
    t.last_edit = None;
    t.hunks = Arc::from(done.hunks);
    t.unstaged = done.unstaged;
    t.marked = Some(done.text);
    if let Some(update) = update {
        t.marks_epoch += 1;
        buffer
            .derived()
            .decor
            .replace(ns, update.span, update.decorations);
    }
    follow_fixed(cx, b);
}

fn mark(at: Pos, kind: VcsKind, face: FaceId, start: Option<Payload>) -> Decoration {
    Decoration {
        range: at..at,
        kind: DecorKind::Fringe {
            side: FringeSide::Left,
            item: FringeItem {
                bitmap: FringeBitmap::Vcs(kind),
                face,
                priority: PRIORITY,
            },
        },
        priority: i32::from(PRIORITY),
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: start,
    }
}

fn clear_marks(ed: &mut Editor, b: BufferId) {
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    buffer.derived().decor.replace(ns, None, Vec::new());
    if let Some(t) = buffer.ext.get_mut::<Tracked>() {
        t.diffed = None;
        t.marked = None;
        t.hunks = Arc::from([]);
        t.unstaged = None;
        t.marks_epoch += 1;
        t.dirty_since = None;
        t.last_edit = None;
    }
}

fn set_bars(cx: &mut Cx<'_>, b: BufferId, on: bool) {
    let ed = cx.editor();
    let Some(faces) = ed.ext.get::<Registered>().copied() else {
        return;
    };
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let version = buffer.version();
    let Some(t) = buffer.ext.get_mut::<Tracked>() else {
        return;
    };
    if t.bars == on {
        return;
    }
    t.bars = on;
    t.marks_epoch += 1;
    let current = t.diffed == Some(version);
    let decorations = match &t.marked {
        Some(text) if on && current => {
            let unstaged = t.unstaged.as_ref().map(|unstaged| &*unstaged.lines);
            mark_change(None, text, &t.hunks, unstaged)
                .map(|c| MarkUpdate::of(text, &t.hunks, unstaged, c, &faces).decorations)
                .unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let lagging = on && !current && t.diffed.is_some();
    buffer.derived().decor.replace(ns, None, decorations);
    if lagging {
        start_diff(cx, b);
    }
}

/// Navigation must work with hidden bars and follow edits made since the last diff.
fn hunk_start_from(ed: &mut Editor, b: BufferId, head: Pos, forward: bool) -> Option<Pos> {
    ed.flush(b);
    let buffer = ed.buffers.get(b)?;
    let t = buffer.ext.get::<Tracked>()?;
    let text = buffer.text();
    if t.diffed == Some(buffer.version()) {
        let count = text.line_count();
        let line = text.line_of(head);
        let after = t.hunks.partition_point(|h| h.marked(count).start <= line);
        return if forward {
            t.hunks[after..]
                .iter()
                .map(|h| hunk_start(text, h))
                .find(|&s| s > head)
        } else {
            t.hunks[..after]
                .iter()
                .rev()
                .map(|h| hunk_start(text, h))
                .find(|&s| s < head)
        };
    }
    let (then, diffed) = (t.marked.as_ref()?, t.diffed?);
    let edits = buffer.changes().since(diffed)?;
    let mut starts = hunk_starts(then, &t.hunks, &edits);
    if forward {
        starts.find(|&s| s > head)
    } else {
        starts.filter(|&s| s < head).last()
    }
}

/// An insertion at the start takes the hunk's position, just as it does for the first mark.
fn hunk_starts<'a>(
    text: &'a Text,
    hunks: &'a [GutterHunk],
    edits: &'a ChangeSet,
) -> impl Iterator<Item = Pos> + 'a {
    hunks
        .iter()
        .map(move |h| edits.map(hunk_start(text, h), Assoc::Before))
}

fn tracked(ed: &Editor, b: BufferId) -> Option<&Tracked> {
    ed.buffers.get(b)?.ext.get::<Tracked>()
}

fn tracked_mut(ed: &mut Editor, b: BufferId) -> Option<&mut Tracked> {
    ed.buffers.get_mut(b)?.ext.get_mut::<Tracked>()
}

struct Attachment {
    file: PathBuf,
    repo: RepoHandle,
    cache: BlobCache,
    path: PathBuf,
    name: RepoPath,
    form: FileForm,
}

fn attachment(ed: &Editor, b: BufferId) -> Result<Attachment, CmdError> {
    let no_gutter = || CmdError::user("No git gutter in this buffer");
    let buffer = ed.buffers.get(b).ok_or_else(no_gutter)?;
    let t = buffer.ext.get::<Tracked>().ok_or_else(no_gutter)?;
    let Attach::Repo { repo, path, name } = &t.attach else {
        return Err(no_gutter());
    };
    // Saved as another file, the buffer keeps the gutter of the old one until the next step.
    if file_of(ed, b).as_ref() != Some(&t.file) {
        return Err(no_gutter());
    }
    Ok(Attachment {
        file: t.file.clone(),
        repo: repo.clone(),
        cache: cache_of(ed, repo).unwrap_or_else(|| BlobCache::shared(repo)),
        path: path.clone(),
        name: name.clone(),
        form: buffer.form(),
    })
}

#[derive(Clone)]
pub struct GutterView {
    pub hunks: Arc<[GutterHunk]>,
}

pub fn gutter_of(ed: &Editor, b: BufferId) -> Option<GutterView> {
    let t = tracked(ed, b)?;
    t.usable_base()?;
    Some(GutterView {
        hunks: Arc::clone(&t.hunks),
    })
}

fn gutter_toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let on = !opt(cx.editor(), ENABLE, inv.buffer, inv.view);
    set_everywhere(cx, inv, ENABLE, on)?;
    cx.editor()
        .message(if on { "Git gutter on" } else { "Git gutter off" });
    Ok(())
}

fn bars_show(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    show_bars(cx, inv, true)
}

fn bars_hide(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    show_bars(cx, inv, false)
}

fn bars_toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let on = !opt(cx.editor(), BARS, inv.buffer, inv.view);
    show_bars(cx, inv, on)
}

fn show_bars(cx: &mut Cx<'_>, inv: &Invocation, on: bool) -> CmdResult {
    set_everywhere(cx, inv, BARS, on)?;
    cx.editor().message(if on {
        "Git gutter bars shown"
    } else {
        "Git gutter bars hidden"
    });
    Ok(())
}

/// A mode or buffer override can mask the session setting in the current buffer.
fn set_everywhere(cx: &mut Cx<'_>, inv: &Invocation, key: Opt<bool>, on: bool) -> CmdResult {
    set_at(cx, key, OptScope::Global, on)?;
    if opt(cx.editor(), key, inv.buffer, inv.view) != on {
        set_at(cx, key, OptScope::Buffer(inv.buffer), on)?;
    }
    Ok(())
}

fn set_at(cx: &mut Cx<'_>, key: Opt<bool>, scope: OptScope, on: bool) -> CmdResult {
    let option = cx
        .editor()
        .reg
        .options
        .id(key.name)
        .ok_or_else(|| CmdError::user(format!("{} is not defined", key.name)))?;
    let request = SetRequest {
        option,
        scope,
        value: Some(Value::Bool(on)),
        source: Source::Session,
    };
    store::set_now(cx, request).map_err(|err| CmdError::user(err.to_string()))
}

fn hunk_next(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    go_to_hunk(cx, inv, true)
}

fn hunk_previous(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    go_to_hunk(cx, inv, false)
}

fn go_to_hunk(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let ed = cx.editor();
    let (b, head) = point(ed, inv.view).ok_or_else(|| CmdError::user("No buffer"))?;
    let at = hunk_start_from(ed, b, head, forward).ok_or_else(|| CmdError::user("No further hunks found"))?;
    set_point(ed, inv.view, at);
    Ok(())
}

fn point(ed: &mut Editor, view: ViewId) -> Option<(BufferId, Pos)> {
    let b = ed.views.get(view)?.buffer;
    ed.flush(b);
    Some((b, ed.views.get(view)?.sels.primary().head))
}

fn set_point(ed: &mut Editor, view: ViewId, at: Pos) {
    if let Some(v) = ed.views.get_mut(view) {
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    }
}

/// The hunk at `line`, else the one before it, else the one after.
fn current_hunk(hunks: &[GutterHunk], line: u32, count: u32) -> Option<usize> {
    hunk_at(hunks, line, count)
        .or_else(|| hunks.iter().rposition(|h| h.marked(count).end <= line))
        .or_else(|| (!hunks.is_empty()).then_some(0))
}

fn hunk_start(text: &Text, hunk: &GutterHunk) -> Pos {
    line_start(text, hunk.marked(text.line_count()).start)
}

struct Fresh {
    text: Text,
    version: Version,
    base: Arc<Base>,
    clean: Clean,
    hunks: Vec<GutterHunk>,
}

async fn fresh_head_diff(core: &AsyncCx, b: BufferId) -> Result<Fresh, CmdError> {
    let ready = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
        reading_of(ed, b)?;
        if let Some(t) = tracked(ed, b).filter(|t| t.shows(buffer.version()))
            && let Some(base) = t.usable_base()
        {
            return Ok::<_, CmdError>(Ok(Fresh {
                text: buffer.text().clone(),
                version: buffer.version(),
                base: Arc::clone(base),
                clean: t.clean,
                hunks: t.hunks.to_vec(),
            }));
        }
        let missing = || CmdError::user("No git gutter in this buffer");
        let job = DiffJob::of(ed, b, None).ok_or_else(missing)?;
        let t = tracked_mut(ed, b).ok_or_else(missing)?;
        let pending = t
            .command_diff(job.version, job.reading)
            .unwrap_or_else(|| Rc::new((job.version, job.reading)));
        t.command = Rc::downgrade(&pending);
        Ok(Err((job, pending)))
    })??;
    let (job, _pending) = match ready {
        Ok(fresh) => return Ok(fresh),
        Err(job) => job,
    };
    let base = Arc::clone(&job.base);
    let done = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |tok| {
            job.run(tok)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
        .map_err(|_| CmdError::Cancelled)?;
    let fresh = Fresh {
        text: done.text.clone(),
        version: done.version,
        base,
        clean: done.clean,
        hunks: done.hunks.clone(),
    };
    core.update(|cx| show_diff(cx, b, done))?;
    Ok(fresh)
}

/// Capture the hunk before waiting for writes, saves or confirmation.
struct Seen {
    file: PathBuf,
    text: Text,
    version: Version,
    base: Arc<Base>,
    hunk: GutterHunk,
}

impl Seen {
    fn find<'a>(&self, buffer: &Buffer, look: &'a Look) -> Option<&'a GutterHunk> {
        if self.file != look.found.file {
            return None;
        }
        let start = line_start(&self.text, self.hunk.lines.start);
        let start = if self.version == look.version {
            start
        } else {
            let edits = buffer.changes().since(self.version)?;
            edits.map(start, Assoc::After)
        };
        self.among(&look.hunks, start, &look.text, &look.head)
    }

    /// Require the same lines on both sides at the mapped position, ignoring line endings.
    /// A merged or split hunk is a different change.
    fn among<'a>(
        &self,
        hunks: &'a [GutterHunk],
        start: Pos,
        text: &Text,
        head: &Base,
    ) -> Option<&'a GutterHunk> {
        let now = |text: &Text, hunk: &GutterHunk| {
            let lines = lines_range(text, &hunk.lines);
            text.slice(lines).to_cow().into_owned()
        };
        let before = |base: &Base, hunk: &GutterHunk| {
            String::from_utf8_lossy(base.lines().lines(hunk.base_lines.clone())).into_owned()
        };
        let same = |a: String, b: String| a.lines().eq(b.lines());
        hunks.iter().find(|found| {
            found.base_lines == self.hunk.base_lines
                && line_start(text, found.lines.start) == start
                && same(now(&self.text, &self.hunk), now(text, found))
                && same(before(&self.base, &self.hunk), before(head, found))
        })
    }
}

async fn seen_hunk(core: &AsyncCx, inv: &Invocation, none: &str) -> Result<Seen, CmdError> {
    let b = inv.buffer;
    let (file, head, inline, marks) = core.update(|cx| {
        let ed = cx.editor();
        let no_buffer = || CmdError::user("No buffer");
        let file = file_of(ed, b).ok_or_else(|| CmdError::user("No git gutter in this buffer"))?;
        let head = point_of(ed, inv).ok_or_else(no_buffer)?;
        let buffer = ed.buffers.get(b).ok_or_else(no_buffer)?;
        let version = buffer.version();
        let inline = shown_at(ed, inv, buffer, head).map(|(s, hunk)| (hunk.clone(), Arc::clone(&s.base)));
        let marks = tracked(ed, b)
            .filter(|t| t.diffed == Some(version))
            .map(|t| Arc::clone(&t.hunks));
        Ok::<_, CmdError>((file, head, inline, marks))
    })??;
    // Text and base are captured before the wait.
    let fresh = fresh_head_diff(core, b).await?;
    let (line, count) = (fresh.text.line_of(head), fresh.text.line_count());
    let current = |hunks: &[GutterHunk]| hunk_at(hunks, line, count).map(|i| hunks[i].clone());
    let hunk = current(&fresh.hunks).ok_or_else(|| CmdError::user(none.to_owned()))?;
    // A newer reading can be installed while the marks of the one before still show.
    let shown = match (&inline, &marks) {
        (Some((shown, base)), _) => *shown == hunk && Arc::ptr_eq(base, &fresh.base),
        (None, Some(marks)) => current(marks).as_ref() == Some(&hunk),
        (None, None) => true,
    };
    if !shown {
        return Err(hunk_changed());
    }
    Ok(Seen {
        file,
        text: fresh.text,
        version: fresh.version,
        base: fresh.base,
        hunk,
    })
}

fn hunk_changed() -> CmdError {
    CmdError::user("The hunk changed meanwhile; try again")
}

fn point_of(ed: &mut Editor, inv: &Invocation) -> Option<Pos> {
    point(ed, inv.view)
        .filter(|(b, _)| *b == inv.buffer)
        .map(|(_, head)| head)
}

/// Start a write before reading the index so the read includes any preceding comparison edit.
async fn for_write(core: &AsyncCx, inv: &Invocation) -> Result<Look, CmdError> {
    let found = core.update(|cx| attachment(cx.editor(), inv.buffer))??;
    let paths = std::slice::from_ref(&found.name);
    let turn = process_buffer::index_turn(core, &found.repo.paths().git_dir, paths, &inv.cancel).await?;
    let mut look = look_at(core, inv).await?;
    if look.found.file != found.file || look.found.repo.paths().git_dir != found.repo.paths().git_dir {
        return Err(hunk_changed());
    }
    look.turn = Some(turn);
    Ok(look)
}

/// Compare both Git copies against one buffer version under the same line-ending rule.
struct Look {
    turn: Option<Rc<IndexTurn>>,
    found: Attachment,
    text: Text,
    version: Version,
    rule: EolRule,
    rule_is_new: bool,
    form: Form,
    clean: Clean,
    head_blob: Option<Arc<str>>,
    head: Arc<Base>,
    index: Option<IndexSide>,
    hunks: Vec<GutterHunk>,
}

struct IndexSide {
    blob: Blob,
    compared: Result<Arc<Compared>, Arc<str>>,
}

struct Compared {
    copies: Copies,
    /// The encoding and byte-order mark of the index copy itself.
    meta: TextMeta,
    unstaged: Vec<GutterHunk>,
}

impl IndexSide {
    fn entry(&self) -> Entry {
        Entry {
            oid: Arc::clone(&self.blob.oid),
            mode: self.blob.mode,
        }
    }
}

impl Look {
    fn file(&self) -> Cow<'_, str> {
        self.found.name.to_str_lossy()
    }

    fn original(&self, base: &Base, hunk: &GutterHunk) -> String {
        buffer_form(
            base.lines(),
            hunk,
            &self.text,
            self.clean,
            self.found.form.meta.eol,
        )
    }

    /// Commands also read unwatched rules in `info/attributes`, global and system config.
    fn tell_rule(&self, cx: &mut Cx<'_>, b: BufferId) {
        if self.rule_is_new {
            let rules = Moved {
                index: false,
                rules: true,
            };
            refresh_base(cx, b, rules);
        }
    }

    fn still_visited(&self, ed: &Editor, b: BufferId) -> bool {
        file_of(ed, b).as_ref() == Some(&self.found.file)
    }

    fn still_shows(&self, ed: &mut Editor, b: BufferId) -> CmdResult {
        ed.flush(b);
        if self.still_visited(ed, b)
            && ed
                .buffers
                .get(b)
                .is_some_and(|buffer| buffer.version() == self.version && buffer.form() == self.found.form)
        {
            Ok(())
        } else {
            Err(CmdError::user("The buffer changed meanwhile; try again"))
        }
    }

    fn index(&self) -> Result<(&IndexSide, &Arc<Compared>), CmdError> {
        let index = self
            .index
            .as_ref()
            .ok_or_else(|| CmdError::user(format!("{} is not in the index", self.file())))?;
        match &index.compared {
            Ok(compared) => Ok((index, compared)),
            Err(why) => Err(CmdError::user(why.to_string())),
        }
    }
}

async fn look_at(core: &AsyncCx, inv: &Invocation) -> Result<Look, CmdError> {
    let b = inv.buffer;
    let (found, file, text, version, reading, asked) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
        let (text, version, file) = (buffer.text().clone(), buffer.version(), FileState::of(buffer));
        let reading = reading_of(ed, b)?.clone();
        let found = attachment(ed, b)?;
        let asked = found.cache.ask_rule(&found.path).map_err(sections::git_error)?;
        Ok::<_, CmdError>((found, file, text, version, reading, asked))
    })??;
    let (cache, path, cancel) = (&found.cache, &found.path, &inv.cancel);
    let mut rule = asked.read(cancel).await.map_err(sections::git_error)?;
    let form = Form::of(&rule, file);
    let head_blob = match &reading.found {
        Found::Blob(oid) => Some(Arc::clone(oid)),
        Found::Added | Found::Untracked => None,
    };
    // `HEAD` can move before the gutter receives the event.
    check_head(&found, head_blob.as_ref(), cancel).await?;
    let head = if form == reading.form {
        HeadSide::Ready(reading.base.clone().map_err(|why| why.error())?)
    } else if let Some(why) = form.misread {
        return Err(CmdError::user(why));
    } else {
        // A different checkout rule can change the base text even with the same blob ID.
        let blob = read_blob(cache, form.route, "HEAD", path, cancel)
            .await
            .map_err(sections::git_error)?;
        if blob.as_ref().map(|blob| &blob.oid) != head_blob.as_ref() {
            return Err(head_changed());
        }
        HeadSide::Bytes(blob.map_or_else(Bytes::new, |blob| blob.data))
    };
    let index = read_blob(cache, form.route, ":", path, cancel)
        .await
        .map_err(sections::git_error)?;
    if rule.line_ends == LineEnds::Auto && form.route == Route::Stored {
        let read = cache.index_has_crlf(path, cancel.clone()).await;
        rule.index_has_crlf = read.map_err(sections::git_error)?;
    }
    let compare = Comparing {
        text: text.clone(),
        meta: file.form.meta,
        rule: rule.clone(),
        decode: form.decode,
        head,
        head_blob: head_blob.clone(),
        index,
    };
    let done = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| compare.run())
        .await
        .map_err(|_| CmdError::Cancelled)??;
    Ok(Look {
        turn: None,
        found,
        text,
        version,
        rule_is_new: rule != reading.rule,
        rule,
        form,
        clean: done.clean,
        head_blob,
        head: done.head,
        index: done.index,
        hunks: done.hunks,
    })
}

async fn check_head(found: &Attachment, expected: Option<&Arc<str>>, cancel: &CancelToken) -> CmdResult {
    let entry = found.cache.head_entry(&found.path, cancel.clone()).await;
    let entry = entry.map_err(sections::git_error)?;
    if entry.as_ref().map(|entry| &entry.oid) != expected {
        return Err(head_changed());
    }
    Ok(())
}

fn head_changed() -> CmdError {
    CmdError::user(ned_git::GitError::HeadMoved.to_string())
}

async fn check_index(look: &Look, cancel: &CancelToken) -> CmdResult {
    let entry = look
        .found
        .cache
        .entry(":", &look.found.path, cancel.clone())
        .await;
    let entry = entry.map_err(sections::git_error)?;
    if entry != look.index.as_ref().map(IndexSide::entry) {
        return Err(CmdError::user(ned_git::GitError::IndexMoved.to_string()));
    }
    Ok(())
}

fn reading_of(ed: &Editor, b: BufferId) -> Result<&Reading, CmdError> {
    let t = tracked(ed, b).ok_or_else(|| CmdError::user("No git gutter in this buffer"))?;
    if let Some((_, why)) = &t.failed {
        return Err(CmdError::user(why.to_string()));
    }
    let reading = t
        .reading
        .as_ref()
        .ok_or_else(|| CmdError::user("The git gutter has not read this file at HEAD yet"))?;
    match &reading.base {
        Ok(_) => Ok(reading),
        Err(why) => Err(why.error()),
    }
}

enum HeadSide {
    Ready(Arc<Base>),
    Bytes(Bytes),
}

struct Comparing {
    text: Text,
    meta: TextMeta,
    rule: EolRule,
    decode: FileForm,
    head: HeadSide,
    head_blob: Option<Arc<str>>,
    index: Option<Blob>,
}

struct Comparison {
    clean: Clean,
    head: Arc<Base>,
    hunks: Vec<GutterHunk>,
    index: Option<IndexSide>,
}

impl Comparing {
    fn run(self) -> Result<Comparison, CmdError> {
        let clean = Clean::of(&self.rule, &self.text, &self.meta);
        let head = match self.head {
            HeadSide::Ready(base) => base,
            HeadSide::Bytes(bytes) => Arc::new(prepare(&bytes, self.decode).map_err(|why| why.error())?),
        };
        let hunks = head.diff_as(&self.text, clean);
        let index = self.index.map(|blob| {
            let compared = decode_again(&blob.data, self.decode)
                .map_err(|why| Arc::from(format!("The index's copy of the file is {why}")))
                .map(|(copy, read)| {
                    let (index, unstaged) = if self.head_blob.as_ref() == Some(&blob.oid) {
                        (Arc::clone(&head), hunks.clone())
                    } else {
                        let index = Base::decoded(&copy, verbatim_meta(&copy, read).eol);
                        let unstaged = index.diff_as(&self.text, clean);
                        (Arc::new(index), unstaged)
                    };
                    Arc::new(Compared {
                        copies: Copies::new(Arc::clone(&head), index),
                        // An empty index entry (git add -N) has no encoding of its own.
                        meta: if blob.data.is_empty() {
                            self.decode.meta
                        } else {
                            read
                        },
                        unstaged,
                    })
                });
            IndexSide { blob, compared }
        });
        Ok(Comparison {
            clean,
            head,
            hunks,
            index,
        })
    }
}

pub(crate) async fn confirm(core: &AsyncCx, inv: &Invocation, question: String, refusal: &str) -> CmdResult {
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(question),
    };
    match ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Bool(true) => Ok(()),
        _ => Err(CmdError::user(refusal.to_owned())),
    }
}

pub(crate) fn name_and_modified(core: &AsyncCx, b: BufferId) -> Result<(Arc<str>, bool), CmdError> {
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
        Ok((Arc::clone(buffer.name()), buffer.modified()))
    })?
}

struct Parts {
    hunk: GutterHunk,
    /// Buffer changes relative to the index.
    unstaged: Vec<GutterHunk>,
    /// Index changes relative to `HEAD`.
    staged: Vec<GutterHunk>,
}

impl Parts {
    /// If the index also changes the neighbouring lines, the hunk may have no unambiguous range.
    fn of(hunk: GutterHunk, text: &Text, clean: Clean, index: &Compared) -> Option<Parts> {
        let hunks = std::slice::from_ref(&hunk);
        let place = index
            .copies
            .places(hunks, text, clean, &index.unstaged)
            .pop()
            .flatten()?;
        Some(Parts {
            staged: index.copies.staged_part(&hunk, place.lines),
            unstaged: place.unstaged,
            hunk,
        })
    }
}

async fn parts_of(core: &AsyncCx, inv: &Invocation, look: &Look, seen: &Seen) -> Result<Parts, CmdError> {
    let hunk = core.update(|cx| {
        look.tell_rule(cx, inv.buffer);
        let ed = cx.editor();
        look.still_shows(ed, inv.buffer)?;
        let hunk = ed.buffers.get(inv.buffer).and_then(|b| seen.find(b, look));
        hunk.cloned().ok_or_else(hunk_changed)
    })??;
    let index = Arc::clone(look.index()?.1);
    let (text, clean) = (look.text.clone(), look.clean);
    let parts = on_pool(core, inv, move || Parts::of(hunk, &text, clean, &index)).await?;
    parts.ok_or_else(index_differs)
}

fn index_differs() -> CmdError {
    CmdError::user("The index also differs around this hunk; use git.status for the whole change")
}

/// Splicing CR lines into an LF blob (or the reverse) joins lines on the next read.
fn check_breaks(index: &Lines, cr_only: bool, replaced: impl Iterator<Item = Range<u32>>) -> CmdResult {
    if index.cr_only != cr_only
        && replaced.map(|lines| lines.len()).sum::<usize>() < index.line_count() as usize
    {
        return Err(index_differs());
    }
    Ok(())
}

/// Require the original index entry at write time so concurrent staging cannot be overwritten.
async fn entry_write(inv: &Invocation, look: &Look, contents: Contents) -> Result<WriteOp, CmdError> {
    let (index, _) = look.index()?;
    let repo = &look.found.repo;
    let oid = match contents {
        Contents::Stored(bytes) => hash_object(repo, None, bytes, true, inv.cancel.clone()).await?,
        Contents::Worktree(bytes) => {
            hash_object(repo, Some(&look.found.name), bytes, true, inv.cancel.clone()).await?
        }
    };
    Ok(WriteOp::replacing_entry(
        &look.found.name,
        index.entry(),
        Some(&oid),
    ))
}

async fn write_index(core: &AsyncCx, inv: &Invocation, look: &Look, update: WriteOp) -> CmdResult {
    core.update(|cx| look.still_shows(cx.editor(), inv.buffer))??;
    process_buffer::run_with_turn(core, &look.found.repo, GitRun::Write(update), look.turn.clone()).await?;
    core.update(|cx| refresh_base(cx, inv.buffer, INDEX_MOVED))?;
    Ok(())
}

const INDEX_MOVED: Moved = Moved {
    index: true,
    rules: false,
};

enum Contents {
    Stored(Bytes),
    /// Git must apply the same filters as `git add`.
    Worktree(Bytes),
}

/// Compute the blob id, applying the clean filters of `path` if given. Only a write stores the object.
pub(crate) async fn hash_object(
    repo: &RepoHandle,
    path: Option<&RepoPath>,
    contents: Bytes,
    write: bool,
    cancel: CancelToken,
) -> Result<Arc<str>, CmdError> {
    let mut args = vec![OsString::from("hash-object")];
    if write {
        args.push("-w".into());
    }
    match path {
        Some(path) => args.extend(["--path".into(), path.to_os_string()]),
        None => args.push("--no-filters".into()),
    }
    args.push("--stdin".into());
    let hashed = repo
        .run(GitInvocation::read(args).input(Input::Bytes(contents)), cancel)
        .await
        .and_then(|output| output.complete_stdout("hash-object"))
        .map_err(sections::git_error)?;
    Ok(Arc::from(String::from_utf8_lossy(&hashed).trim()))
}

/// Stores the comparison's edit while its index entry still matches and returns the stored blob id.
pub(crate) async fn stage_contents(
    core: &AsyncCx,
    repo: &RepoHandle,
    path: &RepoPath,
    entry: Entry,
    contents: Bytes,
    cancel: CancelToken,
    turn: &Rc<IndexTurn>,
) -> Result<Arc<str>, CmdError> {
    let oid = hash_object(repo, Some(path), contents, true, cancel).await?;
    let update = WriteOp::replacing_entry(path, entry, Some(&oid));
    process_buffer::run_with_turn(core, repo, GitRun::Write(update), Some(Rc::clone(turn))).await?;
    Ok(oid)
}

fn removal_write(look: &Look) -> Result<WriteOp, CmdError> {
    let (index, _) = look.index()?;
    Ok(WriteOp::replacing_entry(&look.found.name, index.entry(), None))
}

async fn index_contents(
    core: &AsyncCx,
    inv: &Invocation,
    make: impl FnOnce() -> Result<Bytes, CmdError> + Send + 'static,
) -> Result<Bytes, CmdError> {
    core.services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |_| make())
        .await
        .map_err(|_| CmdError::Cancelled)?
}

/// Replacement ranges must be in order and refer to the original lines.
fn replaced<'a>(
    lines: &Lines,
    parts: impl IntoIterator<Item = (Range<u32>, Cow<'a, str>)>,
    meta: TextMeta,
) -> Result<Bytes, EncodeError> {
    let mut out = String::with_capacity(lines.bytes().len() + 256);
    let mut next = 0;
    for (range, with) in parts {
        out.push_str(&lines.original(next..range.start));
        out.push_str(&with);
        next = range.end;
    }
    out.push_str(&lines.original(next..lines.line_count()));
    // Preserve the line endings already in `out`.
    encode(&Text::from(out.as_str()), &TextMeta { eol: Eol::Lf, ..meta })
}

fn taken(now: &Text, hunk: &GutterHunk, eol: Eol) -> Text {
    let taken = Text::from(now.slice(lines_range(now, &hunk.lines)).to_cow().as_ref());
    as_written(&taken, eol).unwrap_or(taken)
}

/// Apply the buffer's line endings only to inserted lines. Keep the index's other endings intact.
fn staged_contents(
    index: &Base,
    now: &Text,
    hunks: &[GutterHunk],
    meta: TextMeta,
) -> Result<Bytes, EncodeError> {
    let parts = hunks.iter().map(|hunk| {
        let taken = taken(now, hunk, meta.eol);
        let with = taken.slice(0..taken.len()).to_cow().into_owned();
        (hunk.base_lines.clone(), Cow::Owned(with))
    });
    replaced(index.lines(), parts, meta)
}

/// Both copies already have their checkout line endings.
fn unstaged_contents(
    index: &Base,
    head: &Base,
    staged: &[GutterHunk],
    meta: TextMeta,
) -> Result<Bytes, EncodeError> {
    let put_back = staged
        .iter()
        .map(|hunk| (hunk.lines.clone(), head.lines().original(hunk.base_lines.clone())));
    replaced(index.lines(), put_back, meta)
}

fn stored_parts(
    now: &Text,
    hunks: &[GutterHunk],
    rule: &EolRule,
    meta: TextMeta,
    decode: TextMeta,
) -> Result<Vec<(Range<u32>, Bytes)>, EncodeError> {
    // Lone LFs that a save writes as CRLFs can be the first CRs git finds in the file.
    let written = as_written(now, meta.eol);
    let clean = Clean::of(rule, written.as_ref().unwrap_or(now), &meta);
    hunks
        .iter()
        .map(|hunk| {
            let mut lines = taken(now, hunk, meta.eol);
            if clean == Clean::StripCr {
                lines = Text::from(strip_crlf(&lines).as_str());
            }
            Ok((hunk.base_lines.clone(), encode(&lines, &decode)?))
        })
        .collect()
}

fn split_stored(blob: Bytes, decode: TextMeta, base: &Base, which: &str) -> Result<StoredLines, CmdError> {
    StoredLines::split(blob, decode.encoding, base.lines())
        .ok_or_else(|| CmdError::user(format!("{which} cannot be split into lines")))
}

async fn hunk_stage(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    stage(&core, &inv).await
}

async fn stage(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let seen = seen_hunk(core, inv, "Nothing to stage").await?;
    let (name, modified) = name_and_modified(core, inv.buffer)?;
    if modified {
        ask_to_stage_unsaved(core, inv, &name).await?;
    }
    let look = for_write(core, inv).await?;
    let parts = parts_of(core, inv, &look, &seen).await?;
    if parts.unstaged.is_empty() {
        return Err(CmdError::user("The hunk at point is staged already"));
    }
    stage_parts(core, inv, &look, parts).await
}

async fn ask_to_stage_unsaved(core: &AsyncCx, inv: &Invocation, name: &str) -> CmdResult {
    let question = format!("{name} has unsaved changes; stage the hunk as the buffer shows it? ");
    confirm(core, inv, question, "Not staged").await
}

/// For stored blobs, preserve every byte outside the hunk.
async fn stage_parts(core: &AsyncCx, inv: &Invocation, look: &Look, parts: Parts) -> CmdResult {
    let (side, index) = look.index()?;
    let (base, text) = (Arc::clone(index.copies.index()), look.text.clone());
    let meta = look.found.form.written_meta();
    check_breaks(
        base.lines(),
        meta.eol == Eol::Cr,
        parts.unstaged.iter().map(|h| h.base_lines.clone()),
    )?;
    let contents = match look.form.route {
        Route::Checkout => {
            let meta = TextMeta {
                eol: meta.eol,
                ..index.meta
            };
            let make = move || {
                staged_contents(&base, &text, &parts.unstaged, meta)
                    .map_err(|err| CmdError::user(err.to_string()))
            };
            Contents::Worktree(index_contents(core, inv, make).await?)
        }
        Route::Stored => {
            let (blob, rule) = (side.blob.data.clone(), look.rule.clone());
            // `StoredLines` keeps the BOM. Only an empty entry needs one inserted.
            let decode = TextMeta {
                encoding: index.meta.encoding,
                bom: blob.is_empty() && index.meta.bom,
                eol: Eol::Lf,
            };
            let which = format!("The index's copy of {}", look.file());
            let make = move || {
                let lines = split_stored(blob, decode, &base, &which)?;
                let staged = stored_parts(&text, &parts.unstaged, &rule, meta, decode)
                    .map_err(|err| CmdError::user(err.to_string()))?;
                Ok(splice_stage(&lines, &staged))
            };
            Contents::Stored(index_contents(core, inv, make).await?)
        }
    };
    let update = entry_write(inv, look, contents).await?;
    write_index(core, inv, look, update).await?;
    core.update(|cx| cx.editor().message("Hunk staged"))?;
    Ok(())
}

async fn hunk_unstage(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    unstage(&core, &inv).await
}

async fn unstage(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let seen = seen_hunk(core, inv, NOTHING_STAGED).await?;
    let look = for_write(core, inv).await?;
    let parts = parts_of(core, inv, &look, &seen).await?;
    unstage_hunk(core, inv, &look, parts.staged).await
}

async fn unstage_hunk(core: &AsyncCx, inv: &Invocation, look: &Look, staged: Vec<GutterHunk>) -> CmdResult {
    if staged.is_empty() {
        return Err(CmdError::user(NOTHING_STAGED));
    }
    let update = unstage_write(core, inv, look, staged).await?;
    write_index(core, inv, look, update).await?;
    core.update(|cx| cx.editor().message("Hunk unstaged"))?;
    Ok(())
}

const NOTHING_STAGED: &str = "Nothing staged here";

/// Unstaging a new file must remove its entry. An empty blob would stage an empty file.
/// Recheck `HEAD` to avoid undoing a commit made meanwhile.
async fn unstage_write(
    core: &AsyncCx,
    inv: &Invocation,
    look: &Look,
    staged: Vec<GutterHunk>,
) -> Result<WriteOp, CmdError> {
    let update = match &look.head_blob {
        Some(head_blob) => {
            let contents = unstaged_copy(core, inv, look, head_blob, staged).await?;
            entry_write(inv, look, contents).await?
        }
        None => removal_write(look)?,
    };
    Ok(update.expecting_head(&look.found.path, look.head_blob.clone()))
}

/// Reuse `HEAD` bytes when encodings match so unstaging can restore the original blob.
async fn unstaged_copy(
    core: &AsyncCx,
    inv: &Invocation,
    look: &Look,
    head_blob: &Arc<str>,
    staged: Vec<GutterHunk>,
) -> Result<Contents, CmdError> {
    let (side, index) = look.index()?;
    let (base, head) = (Arc::clone(index.copies.index()), Arc::clone(&look.head));
    check_breaks(
        base.lines(),
        head.lines().cr_only,
        staged.iter().map(|h| h.lines.clone()),
    )?;
    match look.form.route {
        Route::Checkout => {
            let meta = index.meta;
            let make = move || {
                unstaged_contents(&base, &head, &staged, meta).map_err(|err| CmdError::user(err.to_string()))
            };
            Ok(Contents::Worktree(index_contents(core, inv, make).await?))
        }
        Route::Stored => {
            let stored = look.found.cache.stored(head_blob, inv.cancel.clone()).await;
            let head_bytes = stored.map_err(sections::git_error)?.ok_or_else(head_changed)?;
            let (blob, meta) = (side.blob.data.clone(), index.meta);
            let head_encoding = look.form.decode.decoder(&head_bytes);
            let copies =
                ["The index's copy", "HEAD's copy"].map(|which| format!("{which} of {}", look.file()));
            let make = move || {
                if head_encoding != meta.encoding {
                    return unstaged_contents(&base, &head, &staged, meta)
                        .map_err(|err| CmdError::user(err.to_string()));
                }
                let index = split_stored(blob, meta, &base, &copies[0])?;
                let head = split_stored(head_bytes, meta, &head, &copies[1])?;
                Ok(splice_unstage(&index, &head, &staged))
            };
            Ok(Contents::Stored(index_contents(core, inv, make).await?))
        }
    }
}

async fn hunk_toggle_staged(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    toggle_staged(&core, &inv).await
}

async fn toggle_staged(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let seen = seen_hunk(core, inv, NOTHING_STAGED).await?;
    let look = for_write(core, inv).await?;
    let parts = parts_of(core, inv, &look, &seen).await?;
    if parts.unstaged.is_empty() {
        return unstage_hunk(core, inv, &look, parts.staged).await;
    }
    let (name, modified) = name_and_modified(core, inv.buffer)?;
    if modified {
        ask_to_stage_unsaved(core, inv, &name).await?;
        core.update(|cx| look.still_shows(cx.editor(), inv.buffer))??;
    }
    stage_parts(core, inv, &look, parts).await
}

async fn hunk_revert(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    revert(&core, &inv, true, false).await
}

async fn hunk_revert_to_head(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    // The preview and the standalone gutter map share this command.
    let peek = matches!(inv.origin, InvokeOrigin::Key | InvokeOrigin::Macro)
        && core.read(|r| {
            let ed = r.editor();
            ed.ext
                .get::<Gutter>()
                .and_then(|g| g.keys)
                .is_some_and(|id| transient::is_active(ed, id))
        })?;
    let write = revert(&core, &inv, true, true);
    if peek {
        return with_peek(&core, &inv, write).await;
    }
    core.update(end_keys)?;
    write.await
}

/// Revert from the index unless the hunk is fully staged or `whole` requests `HEAD`.
/// Keep both saves outside the write turn because a pre-save hook can start another write.
async fn revert(core: &AsyncCx, inv: &Invocation, ask_first: bool, whole: bool) -> CmdResult {
    let b = inv.buffer;
    let seen = seen_hunk(core, inv, "Nothing to discard here").await?;
    let (name, modified) = name_and_modified(core, b)?;
    if modified {
        confirm(core, inv, format!("Buffer {name} modified; save it? "), "Aborted").await?;
        if core.read(|r| file_of(r.editor(), b))?.as_ref() != Some(&seen.file) {
            return Err(hunk_changed());
        }
        // Keep both large save futures out of the revert command's stack frame.
        Box::pin(save::save(core, b, &inv.cancel)).await?;
    }
    let mut look = for_write(core, inv).await?;
    let vfs = Arc::clone(&core.services().vfs);
    let stamps = crate::safety::stamps(&*vfs, &look.found.repo, vec![look.found.name.clone()]).await?;
    let plan = crate::safety::Plan::new("check it and try again").worktree(vfs, stamps);
    let parts = parts_of(core, inv, &look, &seen).await?;
    let file = look.file();
    let to_head = parts.unstaged.is_empty() || whole;
    let discard_staged = to_head && !parts.staged.is_empty();
    if discard_staged {
        let which = if parts.unstaged.is_empty() {
            "staged"
        } else {
            "staged and unstaged"
        };
        let question = format!("Discard {which} hunk in {file}? ");
        confirm(core, inv, question, "Revert canceled").await?;
    } else if ask_first {
        let question = format!("Revert current hunk in {file}? ");
        confirm(core, inv, question, "Revert canceled").await?;
    }
    if discard_staged || ask_first {
        // What another program staged or committed while the question was open would be taken back.
        check_index(&look, &inv.cancel).await?;
        check_head(&look.found, look.head_blob.as_ref(), &inv.cancel).await?;
    }
    plan.check(&look.found.repo).await?;
    let unstaging = if discard_staged {
        let update = unstage_write(core, inv, &look, parts.staged).await?;
        Some(update.only_if(plan.still(&look.found.repo)))
    } else {
        None
    };
    let (base, hunks) = if to_head {
        (&look.head, std::slice::from_ref(&parts.hunk))
    } else {
        (look.index()?.1.copies.index(), parts.unstaged.as_slice())
    };
    let original: Vec<(Range<Pos>, String)> = hunks
        .iter()
        .map(|hunk| (lines_range(&look.text, &hunk.lines), look.original(base, hunk)))
        .collect();
    let version = if let Some(update) = unstaging {
        // The index first: when git refuses the write, the buffer was never touched.
        core.update(|cx| check_put_back(cx, b, &look, &original))??;
        write_index(core, inv, &look, update).await?;
        core.update(|cx| {
            put_back(cx, b, &look, &original).map_err(|err| {
                let place = if look.still_visited(cx.editor(), b) {
                    Cow::Borrowed("the buffer")
                } else {
                    look.file()
                };
                CmdError::user(format!("The hunk is unstaged, but still in {place}: {err}"))
            })
        })??
    } else {
        core.update(|cx| put_back(cx, b, &look, &original))??
    };
    drop(look.turn.take());
    let mut guard = SaveGuard {
        path: &look.found.file,
        version,
        form: None,
        existed: None,
    };
    let saved = Box::pin(save::save_guarded(core, b, &inv.cancel, &mut guard)).await?;
    core.update(|cx| {
        let ed = cx.editor();
        if saved.is_some() {
            ed.message("Hunk reverted");
            return Ok(());
        }
        Err(CmdError::user(if look.still_visited(ed, b) {
            "The hunk is reverted, but not saved: The buffer changed meanwhile".to_owned()
        } else {
            format!("The hunk is still in {}: {OTHER_FILE}", look.file())
        }))
    })?
}

const OTHER_FILE: &str = "The buffer visits another file now";

/// Check before unstaging, then again before editing in case the buffer changed during the write.
fn check_put_back(cx: &mut Cx<'_>, b: BufferId, look: &Look, original: &[(Range<Pos>, String)]) -> CmdResult {
    let ed = cx.editor();
    ed.flush(b);
    let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
    if !look.still_visited(ed, b) {
        return Err(CmdError::user(OTHER_FILE));
    }
    if buffer.version() != look.version || buffer.form() != look.found.form {
        return Err(CmdError::user("The buffer changed meanwhile; revert again"));
    }
    for (range, _) in original {
        user_range(ed, b, range).map_err(|err| CmdError::user(err.to_string()))?;
    }
    Ok(())
}

fn put_back(
    cx: &mut Cx<'_>,
    b: BufferId,
    look: &Look,
    original: &[(Range<Pos>, String)],
) -> Result<Version, CmdError> {
    check_put_back(cx, b, look, original)?;
    let mut tx = cx.edit(b).map_err(|err| CmdError::user(err.to_string()))?;
    // From the last hunk up, so each range is still where the diff found it.
    for (range, text) in original.iter().rev() {
        tx.replace(range.clone(), text)
            .map_err(|err| CmdError::user(err.to_string()))?;
    }
    // Commit the transaction here so the following save sees the reverted text.
    ned_core::edit::commit::commit_buffer(cx, b);
    let buffer = cx.editor().buffers.get(b);
    buffer
        .map(|buffer| buffer.version())
        .ok_or_else(|| CmdError::user("No buffer"))
}

fn lines_range(text: &Text, lines: &Range<u32>) -> Range<Pos> {
    line_start(text, lines.start)..line_start(text, lines.end)
}

pub(crate) enum CompareSides {
    Buffer {
        copy: Text,
        of: FixedOf,
        reading: u64,
        clean: Clean,
    },
    /// `HEAD` and the index, as git stores them: the hunk at point is staged whole.
    Staged { head: Text, index: Text },
    /// Checkout filters can change line contents, so compare the converted blobs directly.
    Checkout { staged: bool, of: FixedOf },
}

pub(crate) struct HunkCompare {
    pub(crate) repo: RepoHandle,
    pub(crate) path: RepoPath,
    pub(crate) sides: CompareSides,
    pub(crate) near: u32,
}

pub(crate) async fn hunk_compare(core: &AsyncCx, inv: &Invocation) -> Result<HunkCompare, CmdError> {
    let look = look_at(core, inv).await?;
    let (line, reading) = core.update(|cx| {
        look.tell_rule(cx, inv.buffer);
        let ed = cx.editor();
        look.still_shows(ed, inv.buffer)?;
        let head = point_of(ed, inv).ok_or_else(|| CmdError::user("No buffer"))?;
        let reading = tracked(ed, inv.buffer)
            .and_then(|t| t.reading.as_ref())
            .map_or(0, |r| r.id);
        Ok::<_, CmdError>((look.text.line_of(head), reading))
    })??;
    // An index that lacks the file, or holds it as `HEAD` does, has no side of its own.
    let index = look
        .index
        .as_ref()
        .filter(|index| Some(&index.blob.oid) != look.head_blob.as_ref())
        .and_then(|index| index.compared.as_ref().ok());
    let hunk = hunk_at(&look.hunks, line, look.text.line_count()).map(|i| look.hunks[i].clone());
    let near = hunk.as_ref().map_or(line, |hunk| hunk.lines.start);
    let staged = match (hunk, index) {
        (Some(hunk), Some(index)) => {
            let (index, text, clean) = (Arc::clone(index), look.text.clone(), look.clean);
            on_pool(core, inv, move || staged_whole(&hunk, &text, clean, &index)).await?
        }
        _ => None,
    };
    let sides = match (look.form.route, index) {
        (Route::Checkout, index) => CompareSides::Checkout {
            staged: staged.is_some(),
            of: if index.is_some() {
                FixedOf::Index
            } else {
                FixedOf::Head
            },
        },
        (Route::Stored, Some(index)) if staged.is_some() => {
            let (head, index) = (Arc::clone(&look.head), Arc::clone(index.copies.index()));
            let (head, index) = on_pool(core, inv, move || (head.text(), index.text())).await?;
            CompareSides::Staged { head, index }
        }
        (Route::Stored, index) => {
            let (of, base, hunks) = match index {
                Some(index) => (FixedOf::Index, index.copies.index(), &index.unstaged),
                None => (FixedOf::Head, &look.head, &look.hunks),
            };
            let copy = FixedCopy {
                base: Arc::clone(base),
                hunks: Arc::from(hunks.as_slice()),
                text: look.text.clone(),
                clean: look.clean,
                eol: look.found.form.meta.eol,
            };
            let copy = on_pool(core, inv, move || copy.text()).await?;
            CompareSides::Buffer {
                copy,
                of,
                reading,
                clean: look.clean,
            }
        }
    };
    Ok(HunkCompare {
        repo: look.found.repo,
        path: look.found.name,
        sides,
        near: staged.unwrap_or(near),
    })
}

/// Returns the starting line in the index only if the entire hunk is staged.
fn staged_whole(hunk: &GutterHunk, text: &Text, clean: Clean, index: &Compared) -> Option<u32> {
    let hunks = std::slice::from_ref(hunk);
    let (copies, against) = (&index.copies, &index.unstaged);
    match copies.places(hunks, text, clean, against).pop().flatten() {
        Some(place) => place.unstaged.is_empty().then_some(place.lines.start),
        None => {
            let unstaged = copies.unstaged_lines(hunks, text, clean, against);
            unstaged.is_empty().then_some(hunk.lines.start)
        }
    }
}

async fn on_pool<T: Send + 'static>(
    core: &AsyncCx,
    inv: &Invocation,
    make: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CmdError> {
    let cpu = &core.services().cpu;
    cpu.run(Prio::Interactive, inv.cancel.clone(), move |_| make())
        .await
        .map_err(|_| CmdError::Cancelled)
}

struct FixedCopy {
    base: Arc<Base>,
    hunks: Arc<[GutterHunk]>,
    text: Text,
    clean: Clean,
    eol: Eol,
}

impl FixedCopy {
    /// Outside hunks, keep the buffer's lines. They match the base after Git's cleanup.
    fn text(&self) -> Text {
        let mut out = String::with_capacity(self.text.len() + 256);
        let mut next = 0;
        for hunk in self.hunks.iter() {
            let range = lines_range(&self.text, &hunk.lines);
            out.extend(self.text.chunks(next..range.start));
            out.push_str(&buffer_form(
                self.base.lines(),
                hunk,
                &self.text,
                self.clean,
                self.eol,
            ));
            next = range.end;
        }
        out.extend(self.text.chunks(next..self.text.len()));
        Text::from(out.as_str())
    }
}

pub(crate) fn fixed_side(ed: &Editor, b: BufferId, of: FixedOf) -> Option<BufferId> {
    let side = tracked(ed, b)?.fixed.as_ref().filter(|side| side.of == of)?;
    ed.buffers.get(side.buffer).is_some().then_some(side.buffer)
}

pub(crate) fn keep_fixed_side(
    cx: &mut Cx<'_>,
    b: BufferId,
    buffer: BufferId,
    of: FixedOf,
    (reading, clean): (u64, Clean),
) {
    if let Some(t) = tracked_mut(cx.editor(), b) {
        let before = t.fixed.replace(FixedSide {
            buffer,
            of,
            reading,
            clean,
            rebuilding: None,
        });
        if let Some(token) = before.and_then(|side| side.rebuilding) {
            token.cancel();
        }
    }
    // The marks of a newer reading may show already.
    follow_fixed(cx, b);
}

/// Pause comparison until both sides use the new line endings or every line may differ.
fn hold_fixed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let stale = ed.buffers.get(*b).and_then(|buffer| {
        let t = buffer.ext.get::<Tracked>()?;
        let (side, before, diffed) = (t.fixed.as_ref()?.buffer, t.marked.as_ref()?, t.diffed?);
        let edits = buffer.changes().since(diffed);
        edits
            .is_none_or(|edits| line_breaks_changed(before, &edits, buffer.text()))
            .then_some(side)
    });
    if let Some(side) = stale {
        compare::session::hold(ed, side);
    }
    Ok(Value::Nil)
}

fn follow_fixed(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(side) = tracked(ed, b)
        .and_then(|t| t.fixed.as_ref())
        .map(|side| side.buffer)
    else {
        return;
    };
    ed.flush(side);
    let old = ed
        .buffers
        .get(side)
        .map(|buffer| (buffer.text().clone(), buffer.version()));
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let (version, eol) = (buffer.version(), buffer.meta().eol);
    let Some(t) = buffer.ext.get_mut::<Tracked>() else {
        return;
    };
    let Some((old, old_version)) = old else {
        t.fixed = None;
        return;
    };
    if !t.shows(version) {
        return;
    }
    let (Some(reading), Some(text), Some(fixed)) = (&t.reading, &t.marked, &mut t.fixed) else {
        return;
    };
    let Ok(head) = &reading.base else {
        return;
    };
    // With `AsIs`, buffer line endings cannot affect the fixed side.
    if fixed.reading == reading.id && (fixed.clean, t.clean) == (Clean::AsIs, Clean::AsIs) {
        compare::session::release(cx, side);
        return;
    }
    let (base, hunks) = match (fixed.of, reading.index_copies(), &t.unstaged) {
        (FixedOf::Index, Some(copies), Some(unstaged)) => (copies.index(), &unstaged.hunks),
        _ => (head, &t.hunks),
    };
    let copy = FixedCopy {
        base: Arc::clone(base),
        hunks: Arc::clone(hunks),
        text: text.clone(),
        clean: t.clean,
        eol,
    };
    (fixed.reading, fixed.clean) = (reading.id, t.clean);
    let token = CancelToken::detached();
    if let Some(older) = fixed.rebuilding.replace(token.clone()) {
        older.cancel();
    }
    let cpu = cx.services().cpu.clone();
    cx.spawn(TaskScope::Detached, "vc gutter compare", move |core| {
        Box::pin(async move {
            let found = cpu
                .run(Prio::Interactive, token.clone(), move |cancel| {
                    compare::base::moved(&old, &copy.text(), old_version, cancel)
                })
                .await;
            let Ok(Ok(change)) = found else {
                return;
            };
            let _ = core.update(|cx| {
                if token.is_cancelled() {
                    return;
                }
                if let Some(change) = change
                    && let Err(err) = compare::base::refill(cx, side, change)
                {
                    cx.editor().messages.push(err.to_string());
                }
                // A later edit has its own diff coming. Leave the comparison on hold until then.
                let ed = cx.editor();
                ed.flush(b);
                if ed.buffers.get(b).map(|buffer| buffer.version()) == Some(version) {
                    compare::session::release(cx, side);
                }
            });
        })
    });
}

/// Match Zed's word diff limit for changes with equal line counts
/// (`docs/legal/THIRD_PARTY.d/inline-diffs.md`).
const REFINE_LINES: usize = 5;

/// Reserve the first hunk line, two rows for counts of hidden lines and one spare row.
fn removed_height(rows: u32) -> u32 {
    rows.saturating_sub(4).max(3)
}

/// A removed line may belong to a string or comment that starts before the hunk.
const CONTEXT_LINES: u32 = 200;

async fn hunk_show(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    show_at_point(&core, &inv, None).await
}

async fn hunk_show_next(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    show_at_point(&core, &inv, Some(true)).await
}

async fn hunk_show_previous(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    show_at_point(&core, &inv, Some(false)).await
}

async fn hunk_show_all(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let view = inv.view;
    let plan = core.update(|cx| {
        let ed = cx.editor();
        let b = ed
            .views
            .get(view)
            .ok_or_else(|| CmdError::user("No buffer"))?
            .buffer;
        ed.flush(b);
        if inline_of(ed, view).is_some_and(|s| s.all && s.buffer == b) {
            hide_inline(ed, view);
            end_keys(cx);
            return Ok(None);
        }
        let keys = ed.ext.get::<Gutter>().and_then(|g| g.keys);
        Ok::<_, CmdError>(Drawing::of(ed, view, b).map(|drawing| (b, drawing, keys)))
    })??;
    let Some((b, drawing, keys)) = plan else {
        return Ok(());
    };
    // Nearby hunks share a parse that can span the whole file.
    // Keep the current preview and page visible until all rows are ready.
    let activity = ned_core::redisplay::modeline::RunningActivity::begin(
        &core,
        "git.hunk_show_all",
        "Preparing inline hunks".into(),
    )?;
    let work = async {
        let fresh = fresh_head_diff(&core, b).await?;
        if fresh.hunks.is_empty() {
            return Err(CmdError::user("No hunk to show"));
        }
        core.services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), move |_| {
                let hunks = fresh.hunks.iter().cloned().map(|h| (h, 0)).collect();
                let drawn = drawing.prepare(view, &fresh.text, &fresh.base, hunks);
                (fresh, drawn)
            })
            .await
            .map_err(CmdError::from)
    };
    let (fresh, drawn) = activity.wait(&inv, work).await??;
    core.update(|cx| {
        let ed = cx.editor();
        check_inline_source(ed, view, b, fresh.version, &fresh.base)?;
        if !owns_inline_keys(ed, view, keys) {
            return Err(CmdError::Cancelled);
        }
        show_hunks(ed, view, b, &fresh, drawn, true);
        start_keys(cx);
        Ok(())
    })?
}

fn owns_inline_keys(ed: &Editor, view: ViewId, keys: Option<TransientId>) -> bool {
    ed.focused_frame().and_then(|f| ed.focused_view(f)) == Some(view)
        && ed.ext.get::<Gutter>().and_then(|g| g.keys) == keys
}

/// A worker can finish before the next gutter step hides previews of an old revision.
fn check_inline_source(
    ed: &mut Editor,
    view: ViewId,
    b: BufferId,
    version: Version,
    base: &Arc<Base>,
) -> CmdResult {
    ed.flush(b);
    let buffer = ed.buffers.get(b).ok_or(CmdError::Cancelled)?;
    if buffer.version() != version {
        return Err(CmdError::user("The buffer changed meanwhile"));
    }
    if ed.views.get(view).is_none_or(|v| v.buffer != b)
        || tracked(ed, b)
            .and_then(Tracked::usable_base)
            .is_none_or(|current| !Arc::ptr_eq(current, base))
    {
        return Err(CmdError::Cancelled);
    }
    Ok(())
}

async fn show_at_point(core: &AsyncCx, inv: &Invocation, step: Option<bool>) -> CmdResult {
    let b = inv.buffer;
    let keys = core.read(|r| r.editor().ext.get::<Gutter>().and_then(|g| g.keys))?;
    let fresh = fresh_head_diff(core, b).await?;
    core.update(|cx| {
        let ed = cx.editor();
        check_inline_source(ed, inv.view, b, fresh.version, &fresh.base)?;
        let update_keys = owns_inline_keys(ed, inv.view, keys);
        let head = ed.views[inv.view].sels.primary().head;
        let count = fresh.text.line_count();
        let line = fresh.text.line_of(head);
        let i = match step {
            None => current_hunk(&fresh.hunks, line, count),
            Some(true) => fresh.hunks.iter().position(|h| hunk_start(&fresh.text, h) > head),
            Some(false) => fresh
                .hunks
                .iter()
                .rposition(|h| hunk_start(&fresh.text, h) < head),
        };
        let i = i.ok_or_else(|| {
            CmdError::user(if step.is_some() {
                "No further hunks found"
            } else {
                "No hunk to show"
            })
        })?;
        let hunk = &fresh.hunks[i];
        let shown = inline_of(ed, inv.view).is_some_and(|s| {
            s.buffer == b
                && s.version == fresh.version
                && Arc::ptr_eq(&s.base, &fresh.base)
                && s.hunks.iter().any(|e| e.hunk == *hunk)
        });
        if step.is_none() && shown {
            hide_hunk(ed, inv.view, hunk);
            if update_keys {
                end_keys(cx);
            }
            return Ok(());
        }
        if step.is_some() || !hunk.covers(line, count) {
            set_point(ed, inv.view, hunk_start(&fresh.text, hunk));
        }
        if !shown && let Some(drawing) = Drawing::of(ed, inv.view, b) {
            let drawn = drawing.prepare(inv.view, &fresh.text, &fresh.base, vec![(hunk.clone(), 0)]);
            show_hunks(ed, inv.view, b, &fresh, drawn, false);
        }
        reveal(ed, inv.view, hunk);
        if update_keys {
            start_keys(cx);
        }
        Ok(())
    })?
}

fn inline_of(ed: &Editor, view: ViewId) -> Option<&Inline> {
    ed.ext.get::<Gutter>()?.inline.iter().find(|s| s.view == view)
}

fn show_hunks(
    ed: &mut Editor,
    view: ViewId,
    b: BufferId,
    fresh: &Fresh,
    mut hunks: PreparedHunks,
    all: bool,
) {
    let kept = inline_of(ed, view).is_some_and(|s| {
        s.buffer == b && s.version == fresh.version && Arc::ptr_eq(&s.base, &fresh.base) && (s.all || all)
    });
    if !kept {
        hide_inline(ed, view);
    }
    if let Some(shown) = inline_of(ed, view) {
        hunks
            .rows
            .retain(|row| !shown.hunks.iter().any(|e| e.hunk == row.hunk));
    }
    let Some((drawn, needs_syntax)) = hunks.install(ed, b) else {
        return;
    };
    let marks_epoch = tracked(ed, b).map_or(0, |t| t.marks_epoch);
    let gutter = ed.ext.get_or_default::<Gutter>();
    let i = match gutter.inline.iter().position(|s| s.view == view) {
        Some(i) => i,
        None => {
            gutter.inline.push(Inline {
                view,
                buffer: b,
                version: fresh.version,
                base: Arc::clone(&fresh.base),
                marks_epoch,
                clean: fresh.clean,
                all,
                needs_syntax: false,
                recolour: None,
                hunks: Vec::new(),
            });
            gutter.inline.len() - 1
        }
    };
    let s = &mut gutter.inline[i];
    s.all |= all;
    s.needs_syntax |= needs_syntax;
    s.hunks.extend(drawn);
    s.hunks
        .sort_by_key(|e| (e.hunk.lines.start, e.hunk.base_lines.start));
}

struct Drawing {
    faces: LookFaces,
    syntax: Option<SnippetFaces>,
    tab: u32,
    wrap: bool,
    blanks: Option<BlankMarks>,
    note: Option<FaceId>,
    height: u32,
}

impl Drawing {
    fn of(ed: &mut Editor, view: ViewId, b: BufferId) -> Option<Drawing> {
        let rows = ed.views.get(view).map_or(24, |v| v.layout.rows());
        Some(Drawing {
            faces: ed.ext.get::<LookFaces>().copied()?,
            tab: opt(ed, TAB_WIDTH, b, view).max(1),
            wrap: !opt(ed, TRUNCATE_LINES, b, view),
            blanks: whitespace(ed, b, view).map(|ws| BlankMarks::of(ed, ws)),
            note: ed.reg.faces.id("shadow"),
            height: removed_height(rows),
            syntax: SnippetFaces::of_buffer(ed, b),
        })
    }

    fn window(&self, hunk: &GutterHunk, offset: u32) -> Range<u32> {
        removed_window(&hunk.base_lines, offset, self.height)
    }
}

fn removed_window(lines: &Range<u32>, offset: u32, height: u32) -> Range<u32> {
    let start = lines.start + offset.min((lines.end - lines.start).saturating_sub(height));
    start..lines.end.min(start + height)
}

struct BlankMarks {
    ws: Whitespace,
    faces: SmallVec<[(Blank, FaceId); 7]>,
}

impl BlankMarks {
    fn of(ed: &Editor, ws: Whitespace) -> BlankMarks {
        let faces = Blank::ALL
            .into_iter()
            .filter_map(|blank| Some((blank, ed.reg.faces.id(blank.face())?)))
            .collect();
        BlankMarks { ws, faces }
    }

    fn faces(&self, line: &str, tab: u32) -> impl Iterator<Item = (Range<usize>, FaceId)> + '_ {
        line_blanks(line, &self.ws, tab)
            .into_iter()
            .filter_map(|(range, blank)| Some((range, self.faces.iter().find(|(b, _)| *b == blank)?.1)))
    }
}

struct PreparedHunks {
    rows: Vec<PreparedHunk>,
    needs_syntax: bool,
}

struct PreparedHunk {
    hunk: GutterHunk,
    window: Range<u32>,
    above: u32,
    decorations: Vec<Decoration>,
}

impl Drawing {
    fn prepare(
        &self,
        view: ViewId,
        text: &Text,
        base: &Base,
        hunks: Vec<(GutterHunk, u32)>,
    ) -> PreparedHunks {
        let windows: Vec<_> = hunks
            .iter()
            .map(|(hunk, offset)| self.window(hunk, *offset))
            .collect();
        let needs_syntax = self.syntax.is_none() && windows.iter().any(|w| !w.is_empty());
        let mut syntax = self.syntax.as_ref().map(|syntax| {
            let removed: Vec<_> = windows.iter().filter(|w| !w.is_empty()).cloned().collect();
            removed_syntax(syntax, base, &removed).into_iter()
        });
        let rows = hunks
            .into_iter()
            .zip(windows)
            .map(|((hunk, _), window)| {
                let faces = syntax
                    .as_mut()
                    .filter(|_| !window.is_empty())
                    .and_then(Iterator::next);
                let (decorations, above) =
                    hunk_decorations(view, text, base, &hunk, window.clone(), faces.as_deref(), self);
                PreparedHunk {
                    hunk,
                    window,
                    above,
                    decorations,
                }
            })
            .collect();
        PreparedHunks { rows, needs_syntax }
    }
}

impl PreparedHunks {
    fn install(self, ed: &mut Editor, b: BufferId) -> Option<(Vec<Expanded>, bool)> {
        let ns = ned_core::decor::namespace(ed, INLINE_NAMESPACE);
        ed.flush(b);
        let decor = &mut ed.buffers.get_mut(b)?.derived().decor;
        let expanded = self
            .rows
            .into_iter()
            .map(|row| Expanded {
                offset: row.window.start - row.hunk.base_lines.start,
                cut: row.window.len() < row.hunk.base_lines.len(),
                hunk: row.hunk,
                above: row.above,
                decorations: row.decorations.into_iter().map(|d| decor.add(ns, d)).collect(),
            })
            .collect();
        Some((expanded, self.needs_syntax))
    }
}

fn hunk_decorations(
    view: ViewId,
    text: &Text,
    base: &Base,
    hunk: &GutterHunk,
    window: Range<u32>,
    syntax: Option<&[LineFaces]>,
    drawing: &Drawing,
) -> (Vec<Decoration>, u32) {
    let faces = &drawing.faces;
    let base_line = |line: u32| String::from_utf8_lossy(base.lines().lines(line..line + 1)).into_owned();
    // Check the limit before copying both sides of a potentially large hunk.
    let (old_words, new_words) =
        if hunk.lines.len() == hunk.base_lines.len() && hunk.base_lines.len() <= REFINE_LINES {
            let removed: Vec<String> = hunk
                .base_lines
                .clone()
                .map(|line| trim_break(&base_line(line)).to_owned())
                .collect();
            let added: Vec<String> = (hunk.lines.clone())
                .map(|line| text.slice(text.line_range(line)).to_cow().into_owned())
                .collect();
            refined(&removed, &added)
        } else {
            (Refinement::default(), Refinement::default())
        };
    let (above, below) = (
        window.start - hunk.base_lines.start,
        hunk.base_lines.end - window.end,
    );
    let mut rows = Vec::with_capacity(window.len() + 2);
    if above > 0 {
        let text = format!("⋯ {above} removed {} above", lines_word(above));
        rows.push(note_row(&text, drawing));
    }
    for (i, line) in window.clone().enumerate() {
        let words = old_words.lines.get((line - hunk.base_lines.start) as usize);
        let words = words.into_iter().flatten();
        let mut spans: Vec<(Range<usize>, FaceId)> = words
            .map(|w| (w.start as usize..w.end as usize, faces.refine_removed))
            .collect();
        let line = base_line(line);
        let line = trim_break(&line);
        if let Some(blanks) = &drawing.blanks {
            spans.extend(blanks.faces(line, drawing.tab));
        }
        spans.extend(syntax.and_then(|s| s.get(i)).into_iter().flatten().cloned());
        let marks = drawing.blanks.is_some();
        rows.push(removed_row(line, &spans, drawing.tab, marks, faces.removed_line));
    }
    if below > 0 {
        let text = format!("⋯ {below} more removed {}", lines_word(below));
        rows.push(note_row(&text, drawing));
    }
    let mut decorations = Vec::with_capacity(2 + new_words.lines.len());
    let mut above_rows = 0;
    if !rows.is_empty() {
        let count = text.line_count();
        let (line, placement) = if hunk.lines.start < count.max(1) {
            above_rows = u32::try_from(rows.len()).unwrap_or(u32::MAX);
            (hunk.lines.start, Placement::Above)
        } else {
            (count - 1, Placement::Below)
        };
        let at = line_start(text, line);
        decorations.push(shown_in(
            view,
            at..at,
            DecorKind::VirtualLines {
                placement,
                rows: Arc::from(rows),
                wrap: drawing.wrap,
                embed: None,
            },
        ));
    }
    if !hunk.lines.is_empty() {
        let tint = DecorKind::LineFace {
            face: faces.added_line,
        };
        decorations.push(shown_in(view, lines_range(text, &hunk.lines), tint));
    }
    // Keep word tints beneath syntax faces so keywords retain their colour.
    for (line, words) in (hunk.lines.start..).zip(&new_words.lines) {
        let start = line_start(text, line);
        for w in words.iter() {
            let range = start + w.start as usize..start + w.end as usize;
            let face = faces.refine_added;
            decorations.push(shown_in(view, range, DecorKind::Underlay { face }));
        }
    }
    (decorations, above_rows)
}

fn lines_word(n: u32) -> &'static str {
    if n == 1 { "line" } else { "lines" }
}

fn note_row(text: &str, drawing: &Drawing) -> VRow {
    let faces: Vec<(Range<u32>, FaceId)> = drawing
        .note
        .map(|face| (0..u32::try_from(text.len()).unwrap_or(u32::MAX), face))
        .into_iter()
        .collect();
    VRow {
        indent: 0,
        text: StyledText {
            text: Arc::from(text),
            faces: Arc::from(faces),
        },
        face: Some(drawing.faces.removed_line),
        extend: true,
    }
}

fn shown_in(view: ViewId, range: Range<Pos>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: 100,
        scope: DecorScope::View(view),
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn refined(removed: &[String], added: &[String]) -> (Refinement, Refinement) {
    if removed.is_empty() || removed.len() != added.len() || removed.len() > REFINE_LINES {
        return (Refinement::default(), Refinement::default());
    }
    let old: Vec<&str> = removed.iter().map(String::as_str).collect();
    let new: Vec<&str> = added.iter().map(String::as_str).collect();
    refine_change(&old, &new)
}

type LineFaces = Vec<(Range<usize>, FaceId)>;

/// Merge overlapping contexts so showing all hunks parses each part of the base at most once.
/// `wanted` must be sorted and disjoint.
fn removed_syntax(syntax: &SnippetFaces, base: &Base, wanted: &[Range<u32>]) -> Vec<Vec<LineFaces>> {
    let lines = base.lines();
    let text = |lines: Range<u32>| String::from_utf8_lossy(base.lines().lines(lines)).into_owned();
    let mut out = Vec::with_capacity(wanted.len());
    let mut rest = wanted;
    while let Some(first) = rest.first() {
        let mut reach = first.end.saturating_add(CONTEXT_LINES);
        let mut n = 1;
        while let Some(next) = rest
            .get(n)
            .filter(|r| r.start.saturating_sub(CONTEXT_LINES) <= reach)
        {
            reach = next.end.saturating_add(CONTEXT_LINES);
            n += 1;
        }
        let (group, after) = rest.split_at(n);
        let mut source = String::new();
        let mut ranges = Vec::with_capacity(n);
        let mut at = first.start.saturating_sub(CONTEXT_LINES);
        for r in group {
            source.push_str(&text(at..r.start));
            let start = source.len();
            source.push_str(&text(r.clone()));
            ranges.push(start..source.len());
            at = r.end;
        }
        source.push_str(&text(at..reach.min(lines.line_count())));
        // Span offsets exclude the leading context.
        let from = ranges[0].start;
        let spans = syntax.highlight(&source, from..ranges[n - 1].end);
        for r in ranges {
            let local = r.start - from..r.end - from;
            let first = spans.partition_point(|(s, _)| s.end <= local.start);
            let faces: LineFaces = spans[first..]
                .iter()
                .take_while(|(s, _)| s.start < local.end)
                .map(|(s, face)| {
                    let start = s.start.max(local.start) - local.start;
                    (start..s.end.min(local.end) - local.start, *face)
                })
                .collect();
            out.push(by_line(&source[r], &faces));
        }
        rest = after;
    }
    out
}

/// Input spans must be sorted and disjoint. Output byte offsets are relative to each line.
fn by_line(text: &str, spans: &[(Range<usize>, FaceId)]) -> Vec<Vec<(Range<usize>, FaceId)>> {
    let mut first = 0;
    let mut at = 0;
    let mut lines = Vec::new();
    for line in text.split_inclusive('\n') {
        let end = at + line.len();
        while spans.get(first).is_some_and(|(r, _)| r.end <= at) {
            first += 1;
        }
        let faces = spans[first..]
            .iter()
            .take_while(|(r, _)| r.start < end)
            .map(|(r, face)| (r.start.max(at) - at..r.end.min(end) - at, *face))
            .collect();
        lines.push(faces);
        at = end;
    }
    lines
}

/// Face ranges refer to the original bytes, with the first face on top.
fn removed_row(line: &str, faces: &[(Range<usize>, FaceId)], tab: u32, marks: bool, tint: FaceId) -> VRow {
    let line = trim_break(line);
    let (text, grown) = displayed(line, tab, marks);
    let faces: Vec<(Range<u32>, FaceId)> = faces
        .iter()
        .map(|(r, face)| (r.start.min(line.len())..r.end.min(line.len()), *face))
        .filter(|(r, _)| !r.is_empty())
        .map(|(r, face)| {
            let at = |offset| u32::try_from(moved(offset, &grown)).unwrap_or(u32::MAX);
            (at(r.start)..at(r.end), face)
        })
        .collect();
    VRow {
        indent: 0,
        text: StyledText {
            text: Arc::from(text),
            faces: Arc::from(faces),
        },
        face: Some(tint),
        extend: true,
    }
}

/// Return each expansion's original byte offset and the number of bytes added there.
fn displayed(line: &str, tab: u32, marks: bool) -> (String, Vec<(usize, usize)>) {
    let tab = tab.max(1) as usize;
    let mut text = String::with_capacity(line.len());
    let mut grown = Vec::new();
    let mut column = 0;
    for (at, c) in line.char_indices() {
        let before = text.len();
        match c {
            '\t' => {
                let width = tab - column % tab;
                let pad = if marks {
                    text.push('»');
                    width - 1
                } else {
                    width
                };
                text.extend(std::iter::repeat_n(' ', pad));
                column += width;
            }
            ' ' if marks => text.push('·'),
            '\u{a0}' if marks => text.push('¤'),
            c => text.push(c),
        }
        if c != '\t' {
            column += 1;
        }
        let grew = text.len() - before - c.len_utf8();
        if grew > 0 {
            grown.push((at, grew));
        }
    }
    (text, grown)
}

fn moved(offset: usize, grown: &[(usize, usize)]) -> usize {
    offset
        + grown
            .iter()
            .take_while(|(at, _)| *at < offset)
            .map(|(_, n)| n)
            .sum::<usize>()
}

fn trim_break(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |l| l.strip_suffix('\r').unwrap_or(l))
}

fn follow_inline(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(gutter) = ed.ext.get_mut::<Gutter>() else {
        return;
    };
    if gutter.inline.is_empty() {
        return;
    }
    let mut kept = Vec::with_capacity(gutter.inline.len());
    let mut gone = Vec::new();
    for mut s in std::mem::take(&mut gutter.inline) {
        let ed = cx.editor();
        ed.flush(s.buffer);
        if !stands(ed, &mut s) {
            gone.push(s);
            continue;
        }
        if s.needs_syntax
            && ned_core::syntax::state::state(ed, s.buffer).is_some_and(|state| state.prepared().is_some())
        {
            redraw_inline(cx, &mut s);
        }
        kept.push(s);
    }
    let ed = cx.editor();
    ed.ext.get_or_default::<Gutter>().inline = kept;
    for s in gone {
        erase(ed, s.buffer, s.decoration_ids());
    }
}

/// The preview is already visible, so parsing can wait for a background worker.
fn redraw_inline(cx: &mut Cx<'_>, s: &mut Inline) {
    let (view, b) = (s.view, s.buffer);
    let ed = cx.editor();
    ed.flush(b);
    let Some(drawing) = Drawing::of(ed, view, b).filter(|d| d.syntax.is_some()) else {
        return;
    };
    let Some(buffer) = ed.buffers.get(b) else { return };
    let text = buffer.text().clone();
    let version = buffer.version();
    let base = Arc::clone(&s.base);
    let hunks = s.hunks.iter().map(|e| (e.hunk.clone(), e.offset)).collect();
    s.needs_syntax = false;
    let ids = s.decoration_ids().collect();
    let token = s.recolour.get_or_insert_with(CancelToken::detached).clone();
    let cpu = cx.services().cpu.clone();
    cx.spawn(TaskScope::Detached, "vc gutter highlight", move |core| {
        Box::pin(async move {
            let Ok((base, drawn)) = cpu
                .run(Prio::Background, token, move |_| {
                    let drawn = drawing.prepare(view, &text, &base, hunks);
                    (base, drawn)
                })
                .await
            else {
                return;
            };
            let _ = core.update(|cx| replace_inline(cx.editor(), view, b, version, &base, ids, drawn));
        })
    });
}

/// Only recolour the same revision and pages. Paging or reopening a preview changes its decoration IDs.
fn replace_inline(
    ed: &mut Editor,
    view: ViewId,
    b: BufferId,
    version: Version,
    base: &Arc<Base>,
    ids: Vec<DecorId>,
    drawn: PreparedHunks,
) {
    if check_inline_source(ed, view, b, version, base).is_err() {
        return;
    }
    let Some(gutter) = ed.ext.get_mut::<Gutter>() else {
        return;
    };
    let Some(i) = gutter.inline.iter().position(|s| s.view == view && s.buffer == b) else {
        return;
    };
    let s = &mut gutter.inline[i];
    if !s.decoration_ids().eq(ids.iter().copied()) {
        // Retry with the current pages if any uncoloured page survived.
        if let Some(buffer) = ed.buffers.get(b) {
            s.needs_syntax |= ids.iter().any(|id| buffer.decor().get(*id).is_some());
        }
        return;
    }
    // Resizing can change the visible lines of a tall removal without changing its decoration IDs.
    let height = removed_height(ed.views.get(view).map_or(24, |v| v.layout.rows()));
    if drawn
        .rows
        .iter()
        .zip(&s.hunks)
        .any(|(row, shown)| row.window != removed_window(&shown.hunk.base_lines, shown.offset, height))
    {
        s.needs_syntax = true;
        return;
    }
    if let Some((hunks, _)) = drawn.install(ed, b) {
        ed.ext.get_or_default::<Gutter>().inline[i].hunks = hunks;
        erase(ed, b, ids);
    }
}

fn stands(ed: &Editor, s: &mut Inline) -> bool {
    let Some(view) = ed.views.get(s.view).filter(|v| v.buffer == s.buffer) else {
        return false;
    };
    let Some(buffer) = ed.buffers.get(s.buffer).filter(|b| b.version() == s.version) else {
        return false;
    };
    let Some(t) = buffer.ext.get::<Tracked>() else {
        return false;
    };
    if t.usable_base().is_none_or(|base| !Arc::ptr_eq(base, &s.base)) {
        return false;
    }
    if t.shows(s.version) && t.clean != s.clean {
        return false;
    }
    if t.marks_epoch != s.marks_epoch && t.diffed == Some(s.version) {
        let has = |hunk: &GutterHunk| {
            let key = |h: &GutterHunk| (h.lines.start, h.base_lines.start);
            t.hunks
                .binary_search_by_key(&key(hunk), key)
                .is_ok_and(|i| t.hunks[i] == *hunk)
        };
        if !s.hunks.iter().all(|e| has(&e.hunk)) {
            return false;
        }
        s.marks_epoch = t.marks_epoch;
    }
    if s.all {
        return true;
    }
    let text = buffer.text();
    let line = text.line_of(view.sels.primary().head);
    s.hunks
        .first()
        .is_some_and(|e| e.hunk.covers(line, text.line_count()))
}

fn erase(ed: &mut Editor, b: BufferId, ids: impl IntoIterator<Item = DecorId>) {
    let ns = ned_core::decor::namespace(ed, INLINE_NAMESPACE);
    ed.flush(b);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        let decor = &mut buffer.derived().decor;
        for id in ids {
            decor.remove(ns, id);
        }
    }
}

fn hide_inline(ed: &mut Editor, view: ViewId) {
    let Some(gutter) = ed.ext.get_mut::<Gutter>() else {
        return;
    };
    let Some(i) = gutter.inline.iter().position(|s| s.view == view) else {
        return;
    };
    let s = gutter.inline.swap_remove(i);
    erase(ed, s.buffer, s.decoration_ids());
}

fn hide_hunk(ed: &mut Editor, view: ViewId, hunk: &GutterHunk) {
    let Some(gutter) = ed.ext.get_mut::<Gutter>() else {
        return;
    };
    let Some(i) = gutter.inline.iter().position(|s| s.view == view) else {
        return;
    };
    let s = &mut gutter.inline[i];
    let Some(j) = s.hunks.iter().position(|e| e.hunk == *hunk) else {
        return;
    };
    let gone = s.hunks.remove(j);
    let b = s.buffer;
    if s.hunks.is_empty() {
        gutter.inline.swap_remove(i);
    }
    erase(ed, b, gone.decorations);
}

fn start_keys(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(keymap) = ed.ext.get::<Registered>().map(|r| r.peek_map) else {
        return;
    };
    end_keys(cx);
    let id = transient::push_transient(
        cx,
        Transient {
            keymap,
            keep: Keep::WhileInMap,
            timeout: None,
            on_exit: Some(Callback::Rust(Rc::new(keys_ended))),
            echo: None,
        },
    );
    cx.editor().ext.get_or_default::<Gutter>().keys = Some(id);
}

fn keys_again(cx: &mut Cx<'_>, inv: &Invocation) {
    let view = inv.view;
    let ed = cx.editor();
    let selected = ed.focused_frame().and_then(|f| ed.focused_view(f)) == Some(view);
    if selected && peek_at_point(ed, inv).is_ok() {
        start_keys(cx);
    }
}

pub(crate) fn end_keys(cx: &mut Cx<'_>) {
    if let Some(id) = cx.editor().ext.get_mut::<Gutter>().and_then(|g| g.keys.take()) {
        transient::pop_transient(cx, id);
    }
}

/// Ending the keymap alone leaves the previews visible.
fn keys_ended(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    if let Some(gutter) = cx.editor().ext.get_mut::<Gutter>() {
        gutter.keys = None;
    }
    Ok(Value::Nil)
}

fn peek_quit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    hide_inline(cx.editor(), inv.view);
    end_keys(cx);
    Ok(())
}

fn shown_at<'a>(
    ed: &'a Editor,
    inv: &Invocation,
    buffer: &Buffer,
    head: Pos,
) -> Option<(&'a Inline, &'a GutterHunk)> {
    let s = inline_of(ed, inv.view).filter(|s| s.buffer == inv.buffer && s.version == buffer.version())?;
    let text = buffer.text();
    let i = s.covering(text.line_of(head), text.line_count())?;
    Some((s, &s.hunks[i].hunk))
}

fn peek_at_point<'a>(
    ed: &'a mut Editor,
    inv: &Invocation,
) -> Result<(&'a Inline, &'a GutterHunk, &'a Buffer), CmdError> {
    let none = || CmdError::user("No hunk shown at point");
    let head = point_of(ed, inv).ok_or_else(none)?;
    let buffer = ed.buffers.get(inv.buffer).ok_or_else(none)?;
    let (shown, hunk) = shown_at(ed, inv, buffer, head).ok_or_else(none)?;
    Ok((shown, hunk, buffer))
}

fn begin_peek(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    core.update(|cx| {
        peek_at_point(cx.editor(), inv)?;
        end_keys(cx);
        Ok(())
    })?
}

/// A prompt needs its own keys. Resume the preview even when the write was cancelled.
async fn with_peek(core: &AsyncCx, inv: &Invocation, write: impl Future<Output = CmdResult>) -> CmdResult {
    begin_peek(core, inv)?;
    let result = write.await;
    core.update(|cx| keys_again(cx, inv))?;
    result
}

fn peek_copy(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (s, hunk, buffer) = peek_at_point(cx.editor(), inv)?;
    let original = buffer_form(s.base.lines(), hunk, buffer.text(), s.clean, buffer.meta().eol);
    kill_new(cx, KillEntry::text(original));
    cx.editor().message("Original hunk content added to kill-ring");
    Ok(())
}

fn peek_scroll_down(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    page(cx.editor(), inv.view, true, false)
}

fn peek_scroll_up(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    page(cx.editor(), inv.view, false, false)
}

fn peek_page_down(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    page(cx.editor(), inv.view, true, true)
}

fn peek_page_up(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    page(cx.editor(), inv.view, false, true)
}

fn page(ed: &mut Editor, view: ViewId, down: bool, page: bool) -> CmdResult {
    let none = || CmdError::user("No hunk shown");
    let (b, head) = point(ed, view).ok_or_else(none)?;
    let s = inline_of(ed, view).filter(|s| s.buffer == b).ok_or_else(none)?;
    let text = ed.buffers.get(b).filter(|buffer| buffer.version() == s.version);
    let text = text.ok_or_else(none)?.text().clone();
    let i = s
        .covering(text.line_of(head), text.line_count())
        .ok_or_else(none)?;
    let (shown, base) = (&s.hunks[i], Arc::clone(&s.base));
    let height = removed_height(ed.views.get(view).map_or(24, |v| v.layout.rows()));
    let rows = if page { height } else { 1 };
    let moved = if down {
        shown.offset.saturating_add(rows)
    } else {
        shown.offset.saturating_sub(rows)
    };
    let lines = &shown.hunk.base_lines;
    let offset = removed_window(lines, moved, height).start - lines.start;
    if offset == shown.offset {
        return Ok(());
    }
    let hunk = shown.hunk.clone();
    let Some((mut drawn, needs_syntax)) = Drawing::of(ed, view, b).and_then(|d| {
        d.prepare(view, &text, &base, vec![(hunk.clone(), offset)])
            .install(ed, b)
    }) else {
        return Ok(());
    };
    let Some(drawn) = drawn.pop() else {
        return Ok(());
    };
    let gutter = ed.ext.get_or_default::<Gutter>();
    let Some(s) = gutter.inline.iter_mut().find(|s| s.view == view) else {
        return Ok(());
    };
    s.needs_syntax |= needs_syntax;
    let old = std::mem::replace(&mut s.hunks[i], drawn);
    erase(ed, b, old.decorations);
    reveal(ed, view, &hunk);
    Ok(())
}

/// Moving point to the hunk may leave its removed lines above the window.
fn reveal(ed: &mut Editor, view: ViewId, hunk: &GutterHunk) {
    let above = inline_of(ed, view)
        .and_then(|s| s.hunks.iter().find(|e| e.hunk == *hunk))
        .map_or(0, |e| e.above);
    if above > 0 {
        ned_core::view::view::reveal_above(ed, view, hunk.lines.start, above);
    }
}

/// Page keys scroll the window unless the preview has hidden lines.
fn cut_at_point(ctx: &KeyCtx<'_>) -> bool {
    let ed = ctx.editor();
    let Some(view) = ctx.view().and_then(|view| ed.views.get(view)) else {
        return false;
    };
    let Some(s) = inline_of(ed, view.id).filter(|s| s.buffer == view.buffer) else {
        return false;
    };
    let Some(buffer) = ed.buffers.get(s.buffer) else {
        return false;
    };
    let text = buffer.text();
    let line = text.line_of(view.sels.primary().head);
    s.covering(line, text.line_count())
        .is_some_and(|i| s.hunks[i].cut)
}

/// Skip confirmation only for unstaged changes. Saving and discarding staged changes still ask.
async fn peek_revert(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    with_peek(&core, &inv, revert(&core, &inv, false, false)).await
}

/// Staging leaves the preview valid because the gutter compares against `HEAD`.
async fn peek_stage(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    with_peek(&core, &inv, stage(&core, &inv)).await
}

async fn peek_unstage(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    with_peek(&core, &inv, unstage(&core, &inv)).await
}

async fn peek_toggle_staged(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    with_peek(&core, &inv, toggle_staged(&core, &inv)).await
}

fn mode(owner: UnitId) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(GUTTER_MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: None,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from(
            "The git gutter of a file buffer: fringe bars for the lines changed against HEAD; its prefix \
             map (`git-hunk-prefix`) moves between the hunks, shows them inline, stages and reverts them.",
        ),
    }
}

fn register(reg: &mut Registrar<'_>) -> Registered {
    let fg = |colour: &str| FaceSpec {
        fg: Some(ColorRef::Palette(Arc::from(colour))),
        ..FaceSpec::default()
    };
    let added = reg.face("git-gutter-added", fg("green"));
    let changed = reg.face("git-gutter-changed", fg("yellow"));
    let removed = reg.face("git-gutter-deleted", fg("red"));
    // Inherit the unstaged colour when the theme supplies no dimmed colour.
    let staged = |colour: &str, unstaged: FaceId| FaceSpec {
        inherit: SmallVec::from_slice(&[unstaged]),
        ..fg(&format!("gutter_staged_{colour}"))
    };
    Registered {
        peek_map: reg.keymap(PEEK_MAP),
        added,
        changed,
        removed,
        staged_added: reg.face("git-gutter-staged-added", staged("green", added)),
        staged_changed: reg.face("git-gutter-staged-changed", staged("yellow", changed)),
        staged_removed: reg.face("git-gutter-staged-deleted", staged("red", removed)),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let registered = register(reg);
    reg.extension(registered);
    let owner = reg.unit();
    reg.mode(mode(owner))?;
    let motions: [(&str, &str, SyncRun); 2] = [
        (
            "git.hunk_next",
            "With the git gutter enabled (`\\[git.gutter_toggle]`): go to the start of the next hunk of the git gutter.",
            hunk_next,
        ),
        (
            "git.hunk_previous",
            "With the git gutter enabled (`\\[git.gutter_toggle]`): go to the start of the previous hunk of the git gutter.",
            hunk_previous,
        ),
    ];
    for (name, doc, run) in motions {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&[GUTTER_MODE]),
            name,
            doc,
            Handler::Sync(run),
        ))?;
    }
    let run_stage: AsyncRun = |core, inv, args| Box::pin(hunk_stage(core, inv, args));
    let run_unstage: AsyncRun = |core, inv, args| Box::pin(hunk_unstage(core, inv, args));
    let run_toggle: AsyncRun = |core, inv, args| Box::pin(hunk_toggle_staged(core, inv, args));
    let run_revert: AsyncRun = |core, inv, args| Box::pin(hunk_revert(core, inv, args));
    let run_revert_to_head: AsyncRun = |core, inv, args| Box::pin(hunk_revert_to_head(core, inv, args));
    let stagings: [(&str, &str, AsyncRun); 5] = [
        (
            "git.hunk_stage",
            "With the git gutter enabled (`\\[git.gutter_toggle]`): stage what is unstaged of the git gutter's hunk at point.",
            run_stage,
        ),
        (
            "git.hunk_unstage",
            "With the git gutter enabled (`\\[git.gutter_toggle]`): unstage what is staged of the git gutter's hunk at point: HEAD's lines back in the index.",
            run_unstage,
        ),
        (
            "git.hunk_toggle_staged",
            "With the git gutter enabled (`\\[git.gutter_toggle]`): stage the git gutter's hunk at point when part of it is unstaged, else unstage it.",
            run_toggle,
        ),
        (
            "git.hunk_revert",
            "With the git gutter enabled (`\\[git.gutter_toggle]`): revert what is unstaged of the git gutter's hunk at point to the index, and save the file; \
             a hunk staged whole goes back to HEAD in the index and the file.",
            run_revert,
        ),
        (
            "git.hunk_revert_to_head",
            "With the git gutter enabled (`\\[git.gutter_toggle]`): revert the git gutter's hunk at point to HEAD, its staged part too, after asking, and save the \
             file.",
            run_revert_to_head,
        ),
    ];
    for (name, doc, run) in stagings {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&[GUTTER_MODE]),
            name,
            doc,
            Handler::Async(run),
        ))?;
    }
    let sync: [(&str, StaticPlace, &str, SyncRun); 10] = [
        (
            "git.gutter_toggle",
            StaticPlace::Anywhere,
            "Turn the git gutter on or off: its hunks of the lines changed against HEAD and their bars \
             (`git.gutter`).",
            gutter_toggle,
        ),
        (
            "git.gutter_bars_show",
            StaticPlace::Anywhere,
            "Show the git gutter's bars (`git.gutter_bars`); its hunk commands work either way.",
            bars_show,
        ),
        (
            "git.gutter_bars_hide",
            StaticPlace::Anywhere,
            "Hide the git gutter's bars (`git.gutter_bars`); its hunk commands still work.",
            bars_hide,
        ),
        (
            "git.gutter_bars_toggle",
            StaticPlace::Anywhere,
            "Show the git gutter's bars, or hide them (`git.gutter_bars`).",
            bars_toggle,
        ),
        (
            "git.peek_quit",
            StaticPlace::States(&["git-hunk-preview"]),
            "In a hunk shown inline (`git.hunk_show`): hide the hunks this window shows inline.",
            peek_quit,
        ),
        (
            "git.peek_copy",
            StaticPlace::States(&["git-hunk-preview"]),
            "In a hunk shown inline (`git.hunk_show`): copy the original lines of the hunk at point to the \
             kill ring.",
            peek_copy,
        ),
        (
            "git.peek_scroll_down",
            StaticPlace::States(&["git-hunk-preview"]),
            "In a hunk shown inline (`git.hunk_show`): show the next removed line of the hunk at point, when \
             they are cut off.",
            peek_scroll_down,
        ),
        (
            "git.peek_scroll_up",
            StaticPlace::States(&["git-hunk-preview"]),
            "In a hunk shown inline (`git.hunk_show`): show the previous removed line of the hunk at point, \
             when they are cut off.",
            peek_scroll_up,
        ),
        (
            "git.peek_page_down",
            StaticPlace::States(&["git-hunk-preview"]),
            "In a hunk shown inline (`git.hunk_show`): show the next page of the removed lines of the hunk \
             at point.",
            peek_page_down,
        ),
        (
            "git.peek_page_up",
            StaticPlace::States(&["git-hunk-preview"]),
            "In a hunk shown inline (`git.hunk_show`): show the previous page of the removed lines of the \
             hunk at point.",
            peek_page_up,
        ),
    ];
    for (name, place, doc, run) in sync {
        reg.command(CommandDef::at(place, name, doc, Handler::Sync(run)))?;
    }
    let run_show: AsyncRun = |core, inv, args| Box::pin(hunk_show(core, inv, args));
    let run_show_next: AsyncRun = |core, inv, args| Box::pin(hunk_show_next(core, inv, args));
    let run_show_previous: AsyncRun = |core, inv, args| Box::pin(hunk_show_previous(core, inv, args));
    let run_show_all: AsyncRun = |core, inv, args| Box::pin(hunk_show_all(core, inv, args));
    let run_peek_revert: AsyncRun = |core, inv, args| Box::pin(peek_revert(core, inv, args));
    let run_peek_stage: AsyncRun = |core, inv, args| Box::pin(peek_stage(core, inv, args));
    let run_peek_unstage: AsyncRun = |core, inv, args| Box::pin(peek_unstage(core, inv, args));
    let run_peek_toggle: AsyncRun = |core, inv, args| Box::pin(peek_toggle_staged(core, inv, args));
    let commands: [(&str, StaticPlace, &str, AsyncRun); 8] = [
        (
            "git.hunk_show",
            StaticPlace::Modes(&[GUTTER_MODE]),
            "With the git gutter enabled (`\\[git.gutter_toggle]`): show the git gutter's hunk at point inline, its removed lines above its lines, or hide it.",
            run_show,
        ),
        (
            "git.hunk_show_next",
            StaticPlace::Modes(&[GUTTER_MODE]),
            "With the git gutter enabled (`\\[git.gutter_toggle]`): go to the next hunk of the git gutter and show it inline.",
            run_show_next,
        ),
        (
            "git.hunk_show_previous",
            StaticPlace::Modes(&[GUTTER_MODE]),
            "With the git gutter enabled (`\\[git.gutter_toggle]`): go to the previous hunk of the git gutter and show it inline.",
            run_show_previous,
        ),
        (
            "git.hunk_show_all",
            StaticPlace::Modes(&[GUTTER_MODE]),
            "With the git gutter enabled (`\\[git.gutter_toggle]`): show every hunk of the git gutter inline in this \
             window, or hide them.",
            run_show_all,
        ),
        (
            "git.peek_revert",
            StaticPlace::States(&["git-hunk-preview"]),
            "In a hunk shown inline (`git.hunk_show`): revert the hunk at point. This skips the usual \
             confirmation for unstaged changes. Ned still asks before saving a modified buffer or \
             discarding staged changes.",
            run_peek_revert,
        ),
        (
            "git.peek_stage",
            StaticPlace::States(&["git-hunk-preview"]),
            "In a hunk shown inline (`git.hunk_show`): stage the hunk at point; it stays shown.",
            run_peek_stage,
        ),
        (
            "git.peek_unstage",
            StaticPlace::States(&["git-hunk-preview"]),
            "In a hunk shown inline (`git.hunk_show`): unstage the hunk at point; it stays shown.",
            run_peek_unstage,
        ),
        (
            "git.peek_toggle_staged",
            StaticPlace::States(&["git-hunk-preview"]),
            "In a hunk shown inline (`git.hunk_show`): stage the hunk at point when part of it is unstaged, \
             else unstage it; it stays shown.",
            run_peek_toggle,
        ),
    ];
    for (name, place, doc, run) in commands {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))?;
    }
    define_predicate(reg, CUT, Predicate::Key(cut_at_point))?;
    reg.background("vc.gutter", step);
    let hooks: [(EventKind, Hook); 2] = [
        (EventKind::BufferModeChanged, major_changed),
        (EventKind::BufferChanged, hold_fixed),
    ];
    for (kind, hook) in hooks {
        reg.on(Subscription {
            id: SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(hook)),
            owner,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf8() -> TextMeta {
        TextMeta::default()
    }

    #[test]
    fn a_text_that_is_not_the_file_s_as_git_reads_it_is_compared_with_nothing() {
        let unmarked = |name: &str| TextMeta {
            encoding: ned_core::files::encoding::named(name).expect("an encoding").0,
            ..utf8()
        };
        let file = |raw, disk| FileState {
            form: FileForm::default(),
            raw,
            mtime: None,
            disk,
        };
        let plain = EolRule::none();
        let filtered = EolRule {
            route: Route::Checkout,
            ..EolRule::none()
        };
        let encoded = EolRule {
            worktree_encoding: Some("UTF-16LE".into()),
            ..EolRule::none()
        };
        for rule in [&plain, &filtered, &encoded] {
            let raw = Form::of(rule, file(true, utf8())).misread;
            assert_eq!(
                raw,
                Some("The buffer shows the bytes of the file raw"),
                "{rule:?}"
            );
        }
        assert_eq!(Form::of(&plain, file(false, utf8())).misread, None);
        let little = file(false, unmarked("UTF-16 LE"));
        assert_eq!(Form::of(&encoded, little).misread, None);
        for disk in [utf8(), unmarked("UTF-16 BE")] {
            assert_eq!(
                Form::of(&encoded, file(false, disk)).misread,
                Some("Git may read the file in another encoding than the buffer"),
                "{disk:?}"
            );
        }
    }

    #[test]
    fn the_index_s_part_of_a_hunk_is_told_by_its_contents() {
        type Part = Option<(Vec<(Range<u32>, Range<u32>)>, Vec<(Range<u32>, Range<u32>)>)>;
        let of = |head: &str, copy: &str, now: &str, clean: Clean, line: u32| -> Part {
            let [head, copy] = [head, copy].map(|text| Arc::new(Base::new(Bytes::from(text.to_owned()))));
            let now = Text::from(now);
            let hunks = head.diff_as(&now, clean);
            let hunk = hunks[hunk_at(&hunks, line, now.line_count()).expect("a hunk")].clone();
            let index = Compared {
                unstaged: copy.diff_as(&now, clean),
                copies: Copies::new(head, copy),
                meta: utf8(),
            };
            let whole = staged_whole(&hunk, &now, clean, &index).is_some();
            let parts = Parts::of(hunk, &now, clean, &index)?;
            assert_eq!(
                whole,
                parts.unstaged.is_empty(),
                "the comparison goes by the same parts"
            );
            let unstaged = parts.unstaged.into_iter().map(|h| (h.lines, h.base_lines));
            let staged = parts.staged.into_iter().map(|h| (h.lines, h.base_lines));
            Some((unstaged.collect(), staged.collect()))
        };
        let head = "a\nb\nc\nd\ne\n";
        let changed = "a\nB\nc\nD\ne\n";
        let first = |index| of(head, index, changed, Clean::AsIs, 1);
        assert_eq!(
            first("a\nb\nC\nd\ne\n"),
            Some((vec![(1..2, 1..2)], vec![])),
            "the staged line between two hunks belongs to neither"
        );
        assert_eq!(
            first("a\nB\nC\nD\ne\n"),
            Some((vec![], vec![(1..2, 1..2)])),
            "one staged hunk over two of the buffer"
        );
        assert_eq!(first("a\nX\ne\n"), None, "one line stands for all three");
        assert_eq!(
            of(head, "a\nb\nC\nd\ne\n", "a\nB\nC\nD\ne\n", Clean::AsIs, 1),
            Some((vec![(1..2, 1..2), (3..4, 3..4)], vec![(2..3, 2..3)])),
            "a hunk staged in part has all its parts"
        );
        let crlf = |text: &str| text.replace('\n', "\r\n");
        let head = "1\n2\n3\n4\n5\n6\n";
        let one = "1\nTWO\nnew\n3\n4\n5\n6\n";
        let cut = Some((vec![(1..3, 1..2)], vec![(1..2, 1..2)]));
        assert_eq!(of(head, &crlf(head), one, Clean::StripCr, 1), cut);
        // As many lines on both sides, but moved: line 3 is the copy's fourth.
        let moved = crlf("X\n1\n2\n3\n4\n5\n");
        let now = crlf("1\n2\nTHREE\n4\nFIVE\n6\n");
        let cut = Some((vec![(2..3, 3..4)], vec![(3..4, 2..3)]));
        assert_eq!(of(head, &moved, &now, Clean::StripCr, 2), cut);
        assert_eq!(
            of(head, &moved, &now, Clean::StripCr, 4),
            None,
            "line 6 is gone from the copy"
        );
        // A deletion below, and a staged change the text has taken back, are no part of the hunk.
        let short = "1\nTWO\n3\n4\n5\n";
        let cut = Some((vec![(1..2, 1..2)], vec![(1..2, 1..2)]));
        assert_eq!(of(head, &crlf(head), short, Clean::StripCr, 1), cut);
        let restored = crlf("1\n2\n3\n4\nX\n6\n");
        assert_eq!(
            of(head, &restored, "1\nTWO\n3\n4\n5\n6\n", Clean::StripCr, 1),
            cut
        );
        let staged = Some((vec![], vec![(2..2, 2..3)]));
        let (copy, now) = (crlf("1\n2\n4\n5\n6\n"), crlf("1\n2\n4\nFIVE\n6\n"));
        assert_eq!(of(head, &copy, &now, Clean::StripCr, 2), staged);
        let beside = "1\n2\nX\n4\n5\n6\n";
        assert_eq!(of(head, beside, "1\nTWO\n3\n4\n5\n6\n", Clean::AsIs, 1), None);
    }

    #[test]
    fn a_command_takes_the_hunk_the_user_saw_or_none() {
        let head = Arc::new(Base::new(Bytes::from_static(b"1\n2\n3\n4\n5\n6\n")));
        let text = Text::from("1\nTWO\n3\n4\nTWO\n6\n");
        let hunk = head.diff(&text)[0].clone();
        let start = line_start(&text, hunk.lines.start);
        let seen = Seen {
            file: PathBuf::from("f"),
            text,
            version: Version(1),
            base: Arc::clone(&head),
            hunk,
        };
        let finds = |now: &str, start: Pos, clean: Clean| {
            let now = Text::from(now);
            let hunks = head.diff_as(&now, clean);
            seen.among(&hunks, start, &now, &head).map(|h| h.lines.clone())
        };
        assert_eq!(finds("1\nTWO\n3\n4\nTWO\n6\n", start, Clean::AsIs), Some(1..2));
        assert_eq!(
            finds("1\r\nTWO\r\n3\r\n", start + 1, Clean::StripCr),
            Some(1..2),
            "line ends"
        );
        assert_eq!(
            finds("1\n2\n3\n4\nTWO\n6\n", start, Clean::AsIs),
            None,
            "it is gone"
        );
        assert_eq!(
            finds("1\nTWO!\n3\n4\nTWO\n6\n", start, Clean::AsIs),
            None,
            "another text"
        );
        assert_eq!(
            finds("1\nTWO\n3!\n4\nTWO\n6\n", start, Clean::AsIs),
            None,
            "it grew"
        );
        assert_eq!(
            finds("1\r\nTWO\r\n3\r\n4\n", start + 1, Clean::AsIs),
            None,
            "a rule changed"
        );
        assert_eq!(
            finds("0\n1\nTWO\n3\n4\n5\n6\n", start + 2, Clean::AsIs),
            Some(2..3),
            "moved"
        );
    }

    #[test]
    fn staged_lines_are_stored_as_git_stores_the_saved_file() {
        let index = Base::new(Bytes::from_static(b"1\n2\n3\n"));
        let auto = EolRule {
            line_ends: LineEnds::Auto,
            ..EolRule::none()
        };
        let crlf = TextMeta {
            eol: Eol::CrLf,
            ..utf8()
        };
        let parts = |now: &str, rule: &EolRule, clean| {
            let now = Text::from(now);
            let hunks = index.diff_as(&now, clean);
            let parts = stored_parts(&now, &hunks, rule, crlf, utf8()).expect("encoded");
            parts.into_iter().map(|(_, bytes)| bytes).collect::<Vec<_>>()
        };
        assert_eq!(parts("1\r\nTWO\r\n3\r\n", &auto, Clean::StripCr), [&b"TWO\n"[..]]);
        // Saving adds CRs to newly typed lines before Git's automatic cleanup strips them.
        assert_eq!(parts("1\nTWO\n3\n", &auto, Clean::AsIs), [&b"TWO\n"[..]]);
        assert_eq!(
            parts("1\nTWO\n3\n", &EolRule::none(), Clean::AsIs),
            [&b"TWO\r\n"[..]]
        );
    }

    #[test]
    fn bases_are_decoded_as_the_buffer() {
        let bom = prepare(b"\xef\xbb\xbfone\ntwo\n", utf8().into()).expect("UTF-8");
        assert_eq!(
            bom.lines().bytes().as_ref(),
            b"one\ntwo\n",
            "the mark is no line's"
        );
        assert!(bom.diff(&Text::from("one\ntwo\n")).is_empty());
        let utf16 = TextMeta {
            encoding: ned_core::files::encoding::named("UTF-16 LE with BOM")
                .expect("an encoding")
                .0,
            ..utf8()
        };
        let base = prepare(b"\xff\xfea\0\n\0b\0\n\0", utf16.into()).expect("UTF-16");
        assert!(base.diff(&Text::from("a\nb\n")).is_empty());
        let marked = TextMeta { bom: true, ..utf16 };
        let base = prepare(b"hello world\n", marked.into()).expect("committed before the mark");
        assert!(base.diff(&Text::from("hello world\n")).is_empty());
        assert!(matches!(
            prepare(b"caf\xe9\n", utf8().into()),
            Err(NoBase::Undecodable(_))
        ));
    }

    #[test]
    fn staging_takes_the_hunks_from_the_buffer_and_writes_the_file_as_it_is() {
        let index = Base::new(Bytes::from_static(b"1\r\n2\r\n3\r\n4\r\n5\r\n"));
        let now = Text::from("1\r\nTWO\r\n3\r\nfour\n5\r\n");
        let hunks = index.diff(&now);
        assert_eq!(hunks.len(), 2);
        let crlf = TextMeta {
            eol: Eol::CrLf,
            ..utf8()
        };
        let staged = staged_contents(&index, &now, &hunks[1..], crlf).expect("written");
        assert_eq!(
            staged.as_ref(),
            b"1\r\n2\r\n3\r\nfour\r\n5\r\n",
            "only the second hunk, its line ending as a save writes it"
        );
        let bom = TextMeta { bom: true, ..crlf };
        let staged = staged_contents(&index, &now, &hunks, bom).expect("written");
        assert_eq!(staged.as_ref(), b"\xef\xbb\xbf1\r\nTWO\r\n3\r\nfour\r\n5\r\n");

        let cr = TextMeta {
            eol: Eol::Cr,
            ..utf8()
        };
        let bytes = Bytes::from_static(b"1\r2\r3\r");
        let index = prepare(&bytes, cr.into()).expect("CR file");
        let now = Text::from("1\nTWO\n3\n");
        let hunks = index.diff(&now);
        assert_eq!(hunks[0].base_lines, 1..2);
        let lines = split_stored(bytes, cr, &index, "index").expect("split at CRs");
        let edits = stored_parts(&now, &hunks, &EolRule::none(), cr, utf8()).expect("encoded");
        let staged = splice_stage(&lines, &edits);
        assert_eq!(staged.as_ref(), b"1\rTWO\r3\r");
        assert_eq!(
            staged_contents(&index, &now, &hunks, cr).expect("written"),
            staged
        );
    }
}
