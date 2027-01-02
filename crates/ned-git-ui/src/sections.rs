// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Repository buffers built by [`GitView`]. All renders share the buffer provider's generation
//! counter so an older render can't overwrite a newer one. Stage from the snapshot installed
//! with the displayed document so the patch matches what the user saw.

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_base::{
    BufferId, CancelToken, ColumnUnit, FaceId, FrameId, Generation, ItemKey, KeymapId, ModeId, Payload, Pos,
    Prio, UnitId, ViewId, defer_drop,
};
use ned_core::buffer::{Buffer, BufferFlags, BufferProvider, BufferSpec, Refresh, kind};
use ned_core::command::Prefix;
use ned_core::command::StaticPlace;
use ned_core::command::args::Args;
use ned_core::compare;
use ned_core::face::{ColorRef, FaceSpec, Weight};
use ned_core::keymap::map;
use ned_core::kill::{self, KillEntry, kill_new};
use ned_core::list::index::{FileRef, Item, ItemKind, LocPos, Target, Visit};
use ned_core::list::target::Flash;
use ned_core::list::{grammar, provider, target};
use ned_core::mode::def::derived_p;
use ned_core::mode::{Detect, ModeDef, ModeKind, activate};
use ned_core::option::opt;
use ned_core::redisplay::DisplayUpdate;
use ned_core::redisplay::modeline::{RunningActivity, Span, set_process, set_running_process};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::stream::{Paint, SectionPainter};
use ned_core::section::visibility::{self, SECTION_MAP, Toggled};
use ned_core::section::{
    IdentityTable, RenderMode, SectionState, SectionWriter, render_doc_with_mode, section_at,
};
use ned_core::select;
use ned_core::value::Value;
use ned_core::view::config::{self, WindowConfig};
use ned_core::view::history::SavedPlace;
use ned_core::view::tab::TabId;
use ned_core::view::{DisplayAction, DisplayParams, Fit, Tab, display_buffer, jumps, ops};
use ned_core::{
    AsyncCx, BufferKind, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, TaskHandle,
    TaskScope,
};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::parse::diff::{DiffSet, FileDiff, FileStatus, Hunk, LineKind};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::class::Classes;
use ned_git::{GitService, Interest, RepoEvent, RepoHandle, RepoSnapshot, Scopes};
use ned_text::{DecorKind, HistoryPolicy, Selection, Text};
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, oneshot, watch};

use crate::AsyncRun;
use crate::SyncRun;
use crate::diff_buffer::{self, ModelItem, Part};
use crate::revision::{self, FileVersion, Purpose, ReadVisit, VisitOrder};
use crate::stash;
use crate::status;

pub use ned_complete::pickers::files::{git_error, git_service as service};

pub const GIT_MODE: &str = "git-page";

pub const MODE_MAP: &str = "git-page";

pub const HUNK_MAP: &str = "on-git-hunk";

pub(crate) const CLICKS: visibility::SectionClicks = visibility::SectionClicks(|ed, ty, how| {
    if ty != "error" && !ed.ext.get::<GitState>()?.visitors.contains_key(ty) {
        return None;
    }
    match how {
        Visit::Here => Some("git.visit"),
        Visit::Other => Some("git.visit_other"),
        Visit::Preview => None,
    }
});

const PENDING_NAMESPACE: &str = "git-pending";

ned_core::option_enum! {
    /// What a visit lights in the file it lands in.
    pub enum VisitHighlight {
        /// Nothing.
        Nothing = "none",
        /// The line point lands on, for a moment.
        Flash = "flash",
    }
}

ned_core::declare_options! {
    /// Keep open Git status buffers up to date in the background after changes settle.
    /// Turn this off for very large repositories to refresh hidden status buffers when you show them.
    pub REFRESH_HIDDEN_STATUS: bool = "git.refresh_hidden_status", default true, scopes GLOBAL,
        example false, apply hidden_status_changed;
    /// What a visit from a git buffer (`git.visit`, `\<git-page>\[git.visit_other]`, `git.preview`, `\[git.visit_worktree]`) lights in
    /// the file it lands in: `none`, or `flash`: the line point
    /// lands on, in the `locus-current` face until half a second passed or the next command starts, on every
    /// visit alike (the file fresh or already open, from a file or from a hunk's line).
    pub VISIT_HIGHLIGHT: VisitHighlight = "git.visit_highlight", default VisitHighlight::Nothing,
        scopes GLOBAL | MODE | BUFFER, example VisitHighlight::Flash;
}

/// A streamed render can leave hunks from two layouts on screen. Keep the layout
/// with the installed item and include it in the stamp used to reuse that item.
#[derive(Hash)]
pub(crate) struct DiffItem<T> {
    pub value: T,
    pub paired: bool,
}

impl<T: Send + Sync + Hash + 'static> DiffItem<T> {
    pub fn item(value: T, paired: bool) -> Item {
        Item::new(ItemKind::Section { depth: 0 }).with_payload(Arc::new(Self { value, paired }))
    }

    pub fn of(item: &Item) -> Option<&Self> {
        item.payload.as_deref()?.downcast_ref::<Self>()
    }

    pub fn stamp(item: &Item) -> Option<u64> {
        let mut h = rustc_hash::FxHasher::default();
        Self::of(item)?.hash(&mut h);
        Some(h.finish())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SectionKind {
    Status,
    /// The `Head:`, `Merge:` and `Push:` lines.
    Head,
    Untracked,
    Unstaged,
    Staged,
    File,
    Hunk,
    Stashes,
    Stash,
    Commits,
    Commit,
    Branch,
    Remote,
    Tag,
    Other(Arc<str>),
}

impl SectionKind {
    pub fn of(ty: &str) -> SectionKind {
        match ty {
            "status" => SectionKind::Status,
            "headers" => SectionKind::Head,
            "untracked" => SectionKind::Untracked,
            "unstaged" => SectionKind::Unstaged,
            "staged" => SectionKind::Staged,
            "file" => SectionKind::File,
            "hunk" => SectionKind::Hunk,
            "stashes" => SectionKind::Stashes,
            "stash" => SectionKind::Stash,
            "unpushed" | "unpulled" | "recent" => SectionKind::Commits,
            "commit" => SectionKind::Commit,
            "branch" => SectionKind::Branch,
            "remote" => SectionKind::Remote,
            "tag" => SectionKind::Tag,
            other => SectionKind::Other(Arc::from(other)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionValue {
    pub kind: SectionKind,
    /// The repository-relative file of a file or hunk section.
    pub file: Option<PathBuf>,
    /// The hunk's index in its file's diff.
    pub hunk: Option<u32>,
    /// The revision of a commit, stash, branch or tag section.
    pub rev: Option<Arc<str>>,
    /// A visit must keep the selected reflog record even if the selector is renumbered.
    pub(crate) stash: Option<Box<ned_git::parse::log::StashEntry>>,
}

pub enum Readiness {
    Waiting,
    Ready,
    /// The first files are available, but the patch is still arriving.
    Streaming,
    /// This part must still be current when the prepared document is installed.
    Snapshot(Scopes),
    Cancelled,
}

impl Readiness {
    pub(crate) fn when(ready: bool) -> Self {
        if ready { Self::Ready } else { Self::Waiting }
    }
}

pub trait GitView: Send + Sync {
    /// Derive from `GIT_MODE` so the view inherits the Git keymap.
    fn mode(&self) -> &str;

    /// These scopes drive both the visible buffer's subscriptions and its refresh decisions.
    fn scopes(&self) -> Scopes;

    /// Views that list commits or stashes can show their authors and dates.
    fn margin(&self, _ed: &Editor) -> Option<&Mutex<crate::log::Margin>> {
        None
    }

    /// Why a query this view runs in addition to the shared snapshot failed.
    fn query_error(&self) -> Option<Arc<str>> {
        None
    }

    /// Retry the view's own queries only when the user asks for a refresh.
    fn retry_queries(&self, _cx: &mut Cx<'_>, _b: BufferId, _repo: &RepoHandle) {}

    /// Whether the view still shows its old listing while a replacement query runs.
    fn awaiting_replacement(&self) -> bool {
        false
    }

    /// A stream wakes the follower on its first rows, failure or confirmed empty result.
    /// Refreshes and previews use the same test as the first visit.
    fn readiness(&self, _repo: &RepoHandle, _snapshot: &RepoSnapshot) -> Readiness {
        Readiness::Ready
    }

    /// Abandon an uninstalled request without changing the displayed document.
    fn cancel_open(&self, _ed: &mut Editor, _b: BufferId) {}

    /// Use the writer's cached visibility to preserve folds. Refreshes build on the CPU pool,
    /// but status can render the head on the core at first open.
    fn build(
        &self,
        repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError>;

    fn side_by_side(&self) -> Option<bool> {
        None
    }

    /// The same view with its layout fixed for the render and its lazy section bodies.
    fn with_layout(&self, _on: bool) -> Option<Arc<dyn GitView>> {
        None
    }

    /// Refreshes values that depend on the editor before the build leaves for the CPU pool.
    fn prepare(&self, _ed: &Editor, _b: BufferId) {}

    /// Runs on the core after the render applies.
    fn rendered(&self, _cx: &mut Cx<'_>, _b: BufferId) {}
}

/// Unstaged compares the worktree with the index. Staged compares the index with `HEAD`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Change {
    Untracked,
    Unstaged,
    Staged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HunkPart {
    Hunk(usize),
    /// The `old mode`/`new mode` pseudo-hunk.
    Modes,
    /// The `rename from`/`rename to` pseudo-hunk.
    Rename,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum What {
    List(Change),
    Untracked(RepoPath),
    File {
        change: Change,
        /// Its index in the list's diff.
        file: usize,
    },
    Hunk {
        change: Change,
        /// The file's index in the list's diff.
        file: usize,
        part: HunkPart,
    },
    Stash(Arc<str>),
    Commit(Arc<str>),
    /// The `GitError!` header.
    Error,
}

#[derive(Clone, Debug)]
pub struct SectionData {
    pub snapshot: Arc<RepoSnapshot>,
    pub what: What,
}

impl SectionData {
    /// Keep snapshots out of reused items. [`Self::of`] reads the displayed document's snapshot.
    pub fn item(_snapshot: &Arc<RepoSnapshot>, what: What) -> Item {
        DiffItem::item(what, false)
    }

    /// A file's index in the diff can change while its text stays the same.
    pub fn stamp(item: &Item) -> Option<u64> {
        DiffItem::<What>::stamp(item)
    }

    pub fn of(ed: &Editor, buf: BufferId, item: &Item) -> Option<SectionData> {
        let what = What::of(item)?.clone();
        let data = ed.buffers.get(buf)?.ext.get::<SectionState>()?.data()?;
        let snapshot = Self::snapshot(data)?;
        Some(SectionData { snapshot, what })
    }

    pub(crate) fn snapshot(data: &Payload) -> Option<Arc<RepoSnapshot>> {
        if let Some(live) = data.downcast_ref::<diff_buffer::DiffDocument>() {
            return Some(Arc::clone(&live.snapshot));
        }
        if let Some(log) = data.downcast_ref::<crate::log::LogDocument>() {
            return Some(Arc::clone(&log.snapshot));
        }
        Arc::clone(data).downcast().ok()
    }
}

impl What {
    pub fn of(item: &Item) -> Option<&What> {
        Some(&DiffItem::<What>::of(item)?.value)
    }
}

/// Views copy these face ids because they build off the editor thread.
#[derive(Clone, Copy, Debug)]
pub struct Faces {
    pub heading: FaceId,
    pub child_count: FaceId,
    pub branch_local: FaceId,
    pub branch_remote: FaceId,
    pub tag: FaceId,
    pub hash: FaceId,
    pub keyword: FaceId,
    pub file_heading: FaceId,
    pub hunk_heading: FaceId,
    pub added: FaceId,
    pub removed: FaceId,
    pub context: FaceId,
    pub error: FaceId,
    pub warning: FaceId,
    pub dimmed: FaceId,
    pub process_ok: FaceId,
    pub process_ng: FaceId,
    pub mode_line: FaceId,
    pub mode_line_error: FaceId,
}

impl Faces {
    pub fn of(ed: &Editor) -> Option<Faces> {
        ed.ext.get::<Faces>().copied()
    }

    fn register(reg: &mut Registrar<'_>) -> Faces {
        let fg = |colour: &str| FaceSpec {
            fg: Some(ColorRef::Palette(Arc::from(colour))),
            ..FaceSpec::default()
        };
        let bold = |spec: FaceSpec| FaceSpec {
            weight: Some(Weight(700)),
            ..spec
        };
        let hunk_heading = FaceSpec {
            bg: Some(ColorRef::Palette(Arc::from("bg-alt"))),
            ..FaceSpec::default()
        };
        Faces {
            heading: reg.face("git-section-heading", bold(fg("yellow"))),
            child_count: reg.face("git-section-child-count", FaceSpec::default()),
            branch_local: reg.face("git-branch-local", fg("accent")),
            branch_remote: reg.face("git-branch-remote", fg("green")),
            tag: reg.face("git-tag", fg("magenta")),
            hash: reg.face("git-hash", fg("accent")),
            keyword: reg.face("git-keyword", fg("magenta")),
            file_heading: reg.face("git-diff-file-heading", bold(FaceSpec::default())),
            hunk_heading: reg.face("git-diff-hunk-heading", hunk_heading),
            added: reg.face("git-diff-added", fg("green")),
            removed: reg.face("git-diff-removed", fg("red")),
            context: reg.face("git-diff-context", FaceSpec::default()),
            error: shared(reg, "error", fg("red")),
            warning: shared(reg, "warning", fg("yellow")),
            dimmed: reg.face("git-dimmed", fg("bg-strong")),
            process_ok: reg.face("git-process-ok", fg("green")),
            process_ng: reg.face("git-process-ng", fg("red")),
            mode_line: reg.face("git-mode-line-process", fg("magenta")),
            mode_line_error: reg.face("git-mode-line-process-error", fg("red")),
        }
    }
}

pub fn counted_heading(w: &mut SectionWriter, faces: &Faces, title: &str, count: impl std::fmt::Display) {
    w.insert(title, Some(faces.heading));
    w.heading(&format!(" ({count})"), Some(faces.child_count));
}

/// Preserve existing faces such as the core's `error` and `warning`.
fn shared(reg: &mut Registrar<'_>, name: &str, fallback: FaceSpec) -> FaceId {
    match reg.editor().reg.faces.id(name) {
        Some(id) => id,
        None => reg.face(name, fallback),
    }
}

#[derive(Debug, Default)]
pub struct RepoUi {
    /// The `GitError!` of the last git command that failed, until a refresh or a command that works.
    error: Mutex<Option<Arc<str>>>,
    comparison_snapshot: Mutex<Option<Arc<RepoSnapshot>>>,
}

impl RepoUi {
    /// Report external changes once when several views render the same worktree. Logged writes
    /// already delivered their classes and paths when they finished.
    fn comparison_changes(&self, snapshot: &Arc<RepoSnapshot>) -> Classes {
        let mut seen = self.comparison_snapshot.lock();
        if seen
            .as_ref()
            .is_some_and(|previous| previous.generation >= snapshot.generation)
        {
            return Classes::empty();
        }
        let Some(previous) = seen.replace(Arc::clone(snapshot)) else {
            return Classes::empty();
        };
        if previous.writes != snapshot.writes {
            return Classes::empty();
        }
        let mut changed = Classes::empty();
        if previous.head.oid != snapshot.head.oid || !Arc::ptr_eq(&previous.refs, &snapshot.refs) {
            changed |= Classes::REFS;
        }
        if !Arc::ptr_eq(&previous.staged, &snapshot.staged) {
            changed |= Classes::INDEX;
        }
        changed
    }

    pub fn error(&self) -> Option<Arc<str>> {
        self.error.lock().clone()
    }

    pub fn set_error(&self, error: Option<Arc<str>>) -> bool {
        let mut slot = self.error.lock();
        let changed = *slot != error;
        *slot = error;
        changed
    }
}

pub type Visitor = Rc<dyn Fn(AsyncCx, BufferId, SectionValue, Visit) -> LocalBoxFuture<'static, CmdResult>>;

#[derive(Default)]
struct GitState {
    /// Every git buffer, in creation order.
    buffers: Vec<BufferId>,
    repos: FxHashMap<PathBuf, Arc<RepoUi>>,
    epoch: u64,
    /// Frames that had system focus at the last visibility sweep.
    focused: SmallVec<[FrameId; 1]>,
    visitors: FxHashMap<Arc<str>, Visitor>,
}

pub fn define_visitor(reg: &mut Registrar<'_>, ty: &str, visitor: Visitor) {
    reg.editor()
        .ext
        .get_or_default::<GitState>()
        .visitors
        .insert(Arc::from(ty), visitor);
}

pub fn repo_ui(ed: &mut Editor, repo: &RepoHandle) -> Arc<RepoUi> {
    let git_state = ed.ext.get_or_default::<GitState>();
    Arc::clone(git_state.repos.entry(repo.paths().git_dir.clone()).or_default())
}

/// The repository state last recorded for this buffer, including updates that left its rows unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rendered {
    generation: Generation,
    writes: u64,
    /// Whether another git process held `index.lock` then.
    busy: bool,
}

/// A hunk's start line survives renumbering on the other side, but can be reused by a different patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SectionTarget {
    pub id: u64,
    pub witness: Option<u64>,
}

/// Whole-list writes can start before their lists have section items.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PendingRow {
    Section(SectionTarget),
    List(Arc<str>),
}

struct Pending {
    /// A placeholder until the repository assigns a write number.
    write: u64,
    /// The snapshot that includes any filesystem deletion in the same plan.
    generation: Generation,
    rows: Rc<[PendingRow]>,
    /// Where the write moved point: renders keep it there until the write is reconciled.
    point: Option<PendingPoint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Successor {
    Section(u64),
    /// The top section of this type (`staged`, `unstaged`), which the write may create.
    List(&'static str),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingPoint {
    pub view: ViewId,
    /// If point leaves this section start, the user moved it.
    pub placed: u64,
    pub target: Successor,
}

/// Keep the indicator visible between busy events during the five-second lock retry.
const WAITING_SHOWN: Duration = Duration::from_secs(6);

struct Waiting {
    span: Span,
    until: Instant,
}

struct Opening {
    visit: Rc<ReadVisit>,
    opened: oneshot::Sender<()>,
    interest: Option<Interest>,
}

pub(crate) struct GitBuffer {
    repo: RepoHandle,
    view: Arc<dyn GitView>,
    ui: Arc<RepoUi>,
    interest: Option<Interest>,
    retry: Option<Interest>,
    hidden_status: Option<Interest>,
    /// A window of a frame's current tab shows it.
    shown: watch::Sender<bool>,
    /// A temporary preview belongs to its caller, even while its first read is pending.
    preview_for: Option<BufferId>,
    opening: Option<Opening>,
    /// Keep the last complete listing across a tab switch, including a read shared with another view.
    pub(crate) returning: bool,
    dirty: bool,
    rendering: bool,
    /// The generation of the newest snapshot its follower heard of.
    heard: Generation,
    wake: Rc<Notify>,
    task: Option<TaskHandle>,
    saved: Vec<(FrameId, TabId, WindowConfig)>,
    rendered: Rendered,
    last: Option<Arc<RepoSnapshot>>,
    /// Point went to the first section after the headers.
    placed: bool,
    pending: Vec<Pending>,
    /// A stream can start while a command is asking for confirmation or building its patch.
    preparing: Option<std::rc::Weak<[PendingRow]>>,
    /// Where a failed write returns point once a stream restores the section table.
    return_to: Option<(ViewId, SectionTarget)>,
    next_pending: u64,
    stash_echo: Option<(u64, String)>,
    waiting: Option<Waiting>,
    /// A running job takes precedence over the slow-read spinner.
    refreshing: bool,
    failed: Option<Arc<str>>,
}

impl Drop for GitBuffer {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.cancel();
        }
    }
}

impl GitBuffer {
    fn update_query_retry(&mut self) -> Option<Arc<str>> {
        let error = self.view.query_error();
        let retry = self.shown() && error.is_some();
        if retry != self.retry.is_some() {
            self.retry = retry.then(|| self.repo.retry_on_change(self.view.scopes()));
        }
        error
    }

    fn shown(&self) -> bool {
        *self.shown.borrow()
    }

    /// The commit picker prepares its first rows while the previous view is still visible.
    fn foreground(&self) -> bool {
        self.shown() || self.opening.is_some() || self.view.mode() == crate::log::LOG_SELECT_MODE
    }

    pub(crate) fn visibility(&self) -> watch::Receiver<bool> {
        self.shown.subscribe()
    }

    pub(crate) fn repo(&self) -> &RepoHandle {
        &self.repo
    }

    pub(crate) fn view(&self) -> &Arc<dyn GitView> {
        &self.view
    }
}

pub(crate) fn ui_buffer(ed: &Editor, b: BufferId) -> Option<&GitBuffer> {
    ed.buffers.get(b)?.ext.get::<GitBuffer>()
}

fn ui_buffer_mut(ed: &mut Editor, b: BufferId) -> Option<&mut GitBuffer> {
    ed.buffers.get_mut(b)?.ext.get_mut::<GitBuffer>()
}

/// Changes the view used by future builds. A build in flight keeps its original layout.
pub(crate) fn set_diff_layout(ed: &mut Editor, b: BufferId, on: bool) -> bool {
    let Some(git) = ui_buffer_mut(ed, b) else {
        return false;
    };
    if git.view.side_by_side() == Some(on) {
        return false;
    }
    let Some(view) = git.view.with_layout(on) else {
        return false;
    };
    git.view = view;
    true
}

/// All buffers for a worktree share one repository actor.
pub async fn repo(core: &AsyncCx, dir: &Path) -> Result<RepoHandle, CmdError> {
    open_repo(core, dir).await.map_err(git_error)
}

pub(crate) async fn open_repo(core: &AsyncCx, dir: &Path) -> Result<RepoHandle, ned_git::GitError> {
    let service = core.update(service).map_err(|_| ned_git::GitError::Closed)?;
    let Some(inv) = core.invocation() else {
        return service.open(dir).await;
    };
    let _activity = RunningActivity::begin(
        core,
        "git.open",
        "Opening repository (checking git --version)".to_owned(),
    )
    .map_err(|_| ned_git::GitError::Closed)?;
    let repo = service.open_cancellable(dir, &inv.cancel).await?;
    // Check for cancellation again because the final reads cannot be interrupted.
    match inv.cancel.check() {
        Ok(()) => Ok(repo),
        Err(_) => Err(ned_git::GitError::Cancelled),
    }
}

/// A linked worktree's Git directory can be outside the worktree.
pub(crate) fn open_with_git_dir(cx: &mut Cx<'_>, git_dir: &Path) -> Option<RepoHandle> {
    let repos = service(cx).repos();
    repos.into_iter().find(|repo| repo.paths().git_dir == git_dir)
}

#[derive(Clone)]
pub(crate) struct WorktreeFile {
    pub(crate) path: PathBuf,
    pub(crate) repo: RepoHandle,
    pub(crate) relative: PathBuf,
    pub(crate) name: RepoPath,
}

/// Resolve symlinks before discovery. A file just created in the editor may have no disk entry yet.
pub(crate) async fn worktree_file(core: &AsyncCx, path: PathBuf) -> Result<Option<WorktreeFile>, CmdError> {
    let vfs = &core.services().vfs;
    let canonical = match vfs.canonicalize(&path).await {
        Ok(real) => real,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let Some((parent, name)) = path.parent().zip(path.file_name()) else {
                return Ok(None);
            };
            vfs.canonicalize(parent)
                .await
                .unwrap_or_else(|_| parent.to_owned())
                .join(name)
        }
        Err(_) => path.clone(),
    };
    let repo = match open_repo(core, canonical.parent().unwrap_or(&canonical)).await {
        Ok(repo) => repo,
        Err(ned_git::GitError::NotARepository(_)) => return Ok(None),
        Err(err) => return Err(git_error(err)),
    };
    let relative = relative_path(&repo, &canonical)?;
    if relative.starts_with(".git") {
        return Ok(None);
    }
    let name = ned_git::blobs::repo_path(&relative).map_err(git_error)?;
    Ok(Some(WorktreeFile {
        path,
        repo,
        relative,
        name,
    }))
}

pub(crate) fn relative_path(repo: &RepoHandle, path: &Path) -> Result<PathBuf, CmdError> {
    let host = ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Git, path);
    ned_platform::path::below(&host, &repo.paths().worktree)
        .ok_or_else(|| CmdError::user(format!("{} is not in the repository", path.display())))
}

/// A Git tool's source stays the same when Save As changes its file and directory.
struct ToolWorktree(PathBuf);

pub(crate) fn bind_tool(ed: &mut Editor, b: BufferId, worktree: &Path) {
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(ToolWorktree(worktree.to_path_buf()));
    }
    update_mode_line(ed, b);
}

pub fn repo_of(ed: &Editor, buffer: BufferId) -> Option<RepoHandle> {
    let b = ed.buffers.get(buffer)?;
    if let Some(git) = b.ext.get::<GitBuffer>() {
        return Some(git.repo.clone());
    }
    if let Some(worktree) =
        revision::blob_worktree(ed, buffer).or_else(|| b.ext.get::<ToolWorktree>().map(|w| w.0.as_path()))
    {
        return ed
            .ext
            .get::<GitService>()?
            .repos()
            .into_iter()
            .find(|repo| repo.paths().worktree == worktree);
    }
    let path = b.file.as_ref().map_or(b.dir.as_path(), |f| f.path.as_path());
    containing_repo(ed, path).map(|(repo, _)| repo)
}

/// The innermost open worktree containing `path`, and its relative name there.
pub(crate) fn containing_repo(ed: &Editor, path: &Path) -> Option<(RepoHandle, PathBuf)> {
    ed.ext
        .get::<GitService>()?
        .repos()
        .into_iter()
        .filter_map(|repo| {
            let relative = relative_path(&repo, path).ok()?;
            Some((repo, relative))
        })
        .max_by_key(|(repo, _)| repo.paths().worktree.as_os_str().len())
}

pub fn buffer_dir(ed: &Editor, inv: &Invocation) -> Option<PathBuf> {
    let b = ed.buffers.get(inv.buffer)?;
    Some(match &b.file {
        Some(file) => ned_platform::fs::ssh::parent(&file.path).unwrap_or_else(|| b.dir.clone()),
        None => inv.directory(ed)?,
    })
}

/// Reuse one buffer per mode and repository, excluding buffers locked to a value.
pub fn find_view(ed: &Editor, repo: &RepoHandle, mode: &str) -> Option<BufferId> {
    reusable_views(ed, mode).find_map(|(b, open)| open.same(repo).then_some(b))
}

pub(crate) fn reusable_views<'a>(
    ed: &'a Editor,
    mode: &str,
) -> impl Iterator<Item = (BufferId, &'a RepoHandle)> {
    let mode = ned_core::mode::named(ed, mode);
    ed.ext
        .get::<GitState>()
        .into_iter()
        .flat_map(|state| &state.buffers)
        .filter_map(move |&b| {
            let buffer = ed.buffers.get(b)?;
            if buffer.major != mode? || buffer.ext.get::<crate::extras::BufferLock>().is_some() {
                return None;
            }
            let git = buffer.ext.get::<GitBuffer>()?;
            git.preview_for.is_none().then(|| (b, git.repo()))
        })
}

pub(crate) fn buffers_of(ed: &Editor, repo: &RepoHandle) -> Vec<BufferId> {
    let Some(git_state) = ed.ext.get::<GitState>() else {
        return Vec::new();
    };
    git_state
        .buffers
        .iter()
        .copied()
        .filter(|&b| ui_buffer(ed, b).is_some_and(|m| m.repo.same(repo)))
        .collect()
}

/// Whether a window of a frame's current tab shows `b`.
pub(crate) fn is_shown(ed: &Editor, b: BufferId) -> bool {
    !windows_showing(ed, b).is_empty()
}

pub fn open_view(
    cx: &mut Cx<'_>,
    repo: &RepoHandle,
    name: &str,
    view: Arc<dyn GitView>,
) -> Result<BufferId, CmdError> {
    // A new buffer, or one that missed a snapshot, is dirty: its follower renders it once it shows.
    let b = view_buffer(cx, repo, name, view)?;
    show(cx, b)?;
    Ok(b)
}

/// Show the heading immediately while the follower prepares the first listing.
pub(crate) fn show_with_heading(
    cx: &mut Cx<'_>,
    b: BufferId,
    heading: impl FnOnce(&mut SectionWriter),
) -> CmdResult {
    let buffer = cx.editor().buffers.get(b);
    if buffer.is_some_and(|buf| buf.ext.get::<SectionState>().is_none()) {
        let mut w = SectionWriter::new();
        heading(&mut w);
        ned_core::section::render_inline(cx, b, w.finish()).map_err(|err| CmdError::user(err.to_string()))?;
    }
    show(cx, b).map(drop)
}

/// Find or create the buffer without showing it.
pub fn view_buffer(
    cx: &mut Cx<'_>,
    repo: &RepoHandle,
    name: &str,
    view: Arc<dyn GitView>,
) -> Result<BufferId, CmdError> {
    match find_view(cx.editor(), repo, view.mode()) {
        Some(b) => Ok(b),
        None => create_view(cx, repo, name, view),
    }
}

pub(crate) fn create_view(
    cx: &mut Cx<'_>,
    repo: &RepoHandle,
    name: &str,
    view: Arc<dyn GitView>,
) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let git = ned_core::mode::named(ed, GIT_MODE);
    let mode = ned_core::mode::named(ed, view.mode())
        .filter(|&m| git.is_some_and(|git| derived_p(&ed.reg.modes, m, git)))
        .ok_or_else(|| CmdError::user(format!("No git mode named {}", view.mode())))?;
    let spec = BufferSpec {
        history: HistoryPolicy::None,
        ..BufferSpec::new(name, BufferKind::Special)
            .tool(kind::GIT)
            .in_dir(repo.paths().worktree.clone())
            .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS)
    };
    let b = ed.create_buffer(spec);
    activate::set_major(cx, b, mode).map_err(|err| CmdError::user(err.to_string()))?;
    let ed = cx.editor();
    crate::status_look::prepare(ed, b);
    crate::selection::prepare(ed, b);
    let ui = repo_ui(ed, repo);
    let hidden_status = (view.mode() == status::STATUS_MODE
        && opt(ed, REFRESH_HIDDEN_STATUS, b, ViewId::default()))
    .then(|| repo.keep_status_current());
    let wake = Rc::new(Notify::new());
    let buffer = ed
        .buffers
        .get_mut(b)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    buffer.provider = Some(Rc::new(ViewProvider));
    buffer.ext.insert(SectionPainter(paint_sections));
    buffer.ext.insert(CLICKS);
    buffer.ext.insert(GitBuffer {
        repo: repo.clone(),
        view,
        ui,
        interest: None,
        retry: None,
        hidden_status,
        shown: watch::Sender::new(false),
        preview_for: None,
        opening: None,
        returning: false,
        dirty: true,
        rendering: false,
        heard: Generation::default(),
        wake: Rc::clone(&wake),
        task: None,
        saved: Vec::new(),
        rendered: Rendered::default(),
        last: None,
        placed: false,
        pending: Vec::new(),
        preparing: None,
        return_to: None,
        next_pending: 0,
        stash_echo: None,
        waiting: None,
        refreshing: false,
        failed: None,
    });
    ed.ext.get_or_default::<GitState>().buffers.push(b);
    update_mode_line(ed, b);
    start_follower(cx, b, repo.clone(), wake);
    Ok(b)
}

fn start_follower(cx: &mut Cx<'_>, b: BufferId, repo: RepoHandle, wake: Rc<Notify>) {
    let task = cx.spawn(TaskScope::Detached, "git-follow", move |core| {
        Box::pin(follow(core, b, repo, wake))
    });
    if let Some(git) = ui_buffer_mut(cx.editor(), b) {
        git.task = Some(task);
    }
}

/// The service may already have a different checkout at the old path.
pub(crate) fn displayed_checkout(ed: &Editor, paths: &ned_git::RepoPaths) -> Option<RepoHandle> {
    ed.ext.get::<GitState>()?.buffers.iter().find_map(|&b| {
        let repo = ui_buffer(ed, b)?.repo();
        (repo.paths() == paths).then(|| repo.clone())
    })
}

/// Preserve the rows, folds and window histories while the moved checkout refreshes.
pub(crate) fn worktree_moved(cx: &mut Cx<'_>, old: &RepoHandle, new: &RepoHandle) {
    // The administrative directory and the log survive the move. Generations start over.
    defer_drop(repo_ui(cx.editor(), new).comparison_snapshot.lock().take());
    diff_buffer::models(cx).forget(&old.paths().worktree);
    for b in buffers_of(cx.editor(), old) {
        let ed = cx.editor();
        invalidate_render(ed, b);
        let Some(buffer) = ed.buffers.get_mut(b) else {
            continue;
        };
        buffer.dir.clone_from(&new.paths().worktree);
        crate::diff_look::worktree_moved(buffer);
        let Some(git) = buffer.ext.get_mut::<GitBuffer>() else {
            continue;
        };
        if let Some(task) = git.task.take() {
            task.cancel();
        }
        let wake = Rc::clone(&git.wake);
        git.repo = new.clone();
        git.interest = git.shown().then(|| new.interest(git.view.scopes()));
        if let Some(opening) = &mut git.opening
            && let Some(interest) = &mut opening.interest
        {
            *interest = new.interest(interest.scopes());
        }
        git.hidden_status = git.hidden_status.as_ref().map(|_| new.keep_status_current());
        git.retry = None;
        git.returning = true;
        git.dirty = false;
        git.rendering = false;
        git.heard = Generation::default();
        git.rendered = Rendered::default();
        git.pending.clear();
        let prefix = match git.view.mode() {
            status::STATUS_MODE => Some(""),
            crate::process_buffer::PROCESS_MODE => Some("process: "),
            diff_buffer::DIFF_MODE => Some("diff: "),
            _ => None,
        };
        if let Some(prefix) = prefix
            && buffer.name().as_ref() == format!("{prefix}{}", status::repo_name(old))
        {
            ed.buffers
                .rename(b, &format!("{prefix}{}", status::repo_name(new)));
        }
        wake.notify_one();
        start_follower(cx, b, new.clone(), wake);
    }
}

fn hidden_status_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let Some(state) = ed.ext.get::<GitState>() else {
        return Ok(Value::Nil);
    };
    let enabled = matches!(args.first(), Some(Value::Bool(true)));
    for b in state.buffers.clone() {
        if let Some(git) = ui_buffer_mut(ed, b)
            && git.view.mode() == status::STATUS_MODE
            && git.hidden_status.is_some() != enabled
        {
            git.hidden_status = enabled.then(|| git.repo.keep_status_current());
            if enabled && git.dirty {
                git.wake.notify_one();
            }
        }
    }
    Ok(Value::Nil)
}

/// The windows of the frames' current tabs that show `b`.
pub(crate) fn windows_showing(ed: &Editor, b: BufferId) -> SmallVec<[ViewId; 2]> {
    ed.frames
        .iter()
        .filter(|(id, _)| {
            ned_core::server::frontend_of(ed, *id).is_some() && !ned_core::server::quick_hidden(ed, *id)
        })
        .filter_map(|(_, frame)| frame.tab())
        .flat_map(Tab::windows)
        .filter(|v| ed.views.get(*v).is_some_and(|view| view.buffer == b))
        .collect()
}

fn saved_layout(buffer: &mut Buffer, frame: FrameId, tab: TabId) -> Option<&mut WindowConfig> {
    buffer
        .ext
        .get_mut::<GitBuffer>()?
        .saved
        .iter_mut()
        .find(|(f, t, _)| (*f, *t) == (frame, tab))
        .map(|(_, _, layout)| layout)
}

fn set_origin(layout: &mut WindowConfig, origin: config::WindowRecord) {
    if let Some((i, record)) = layout
        .windows_mut()
        .into_iter()
        .enumerate()
        .find(|(_, record)| record.view == origin.view)
    {
        *record = origin;
        layout.selected = i;
    }
}

/// Each tab returns to the layout it had before showing this buffer.
pub(crate) fn save_window_configuration(ed: &mut Editor, b: BufferId) {
    let Some(frame) = ed.focused_frame() else {
        return;
    };
    let Some(tab) = ed.frames.get(frame).and_then(|f| f.tab()) else {
        return;
    };
    let id = tab.id;
    if target::shown_in(ed, tab, b).is_some() {
        let Some(view) = ed.views.get(tab.selected).filter(|v| v.buffer != b) else {
            return;
        };
        if let Some(origin) = config::record_window(ed, view)
            && let Some([preview, from]) = ed.buffers.pair_mut(b, view.buffer)
            && let Some(saved) = saved_layout(preview, frame, id)
        {
            // A list opened beside the preview also saved that preview. Both quits
            // need the original splits, each with its own return buffer and point.
            if let Some(parent) = saved_layout(from, frame, id) {
                let selected = parent.selected;
                let windows = parent.windows_mut();
                if windows.iter().any(|w| w.restored == Some(b))
                    && let Some(previous) = windows.into_iter().nth(selected)
                    && previous.view == origin.view
                {
                    let previous = previous.clone();
                    parent.clone_from(saved);
                    set_origin(parent, previous);
                }
            }
            set_origin(saved, origin);
        }
        return;
    }
    let config = WindowConfig::of_tab(ed, tab);
    if let Some(git) = ui_buffer_mut(ed, b) {
        git.saved.retain(|&(f, t, _)| (f, t) != (frame, id));
        git.saved.push((frame, id, config));
    }
}

pub(crate) fn show(cx: &mut Cx<'_>, b: BufferId) -> Result<ViewId, CmdError> {
    save_window_configuration(cx.editor(), b);
    let params = DisplayParams {
        height: Fit::Max(100),
        select: true,
        no_other_window: false,
        dedicated: false,
    };
    display_buffer(cx, b, DisplayAction::Same, params)
        .ok_or_else(|| CmdError::user("No window to show it in"))
}

pub fn show_other(cx: &mut Cx<'_>, b: BufferId, select: bool) -> Result<ViewId, CmdError> {
    let ed = cx.editor();
    if let Some(view) = target::selected_window(ed)
        && ned_core::view::flushed_buffer_of(ed, view)? == b
    {
        return Ok(view);
    }
    save_window_configuration(cx.editor(), b);
    let params = DisplayParams {
        height: Fit::ContentRows { max_rows: 25 },
        select,
        no_other_window: false,
        dedicated: false,
    };
    let shown = if !select && ui_buffer(cx.editor(), b).is_some_and(|git| git.preview_for.is_some()) {
        ned_core::edit_session::show_aside(cx, b, DisplayAction::Other, params)
    } else {
        display_buffer(cx, b, DisplayAction::Other, params)
    };
    shown.ok_or_else(|| CmdError::user("No window to show it in"))
}

pub(crate) fn preview(cx: &mut Cx<'_>, b: BufferId, from: BufferId) -> CmdResult {
    ui_buffer_mut(cx.editor(), b)
        .ok_or(CmdError::Cancelled)?
        .preview_for = Some(from);
    show_read(cx, b, Visit::Preview)
}

pub(crate) enum PreviewEnd {
    Toggle,
    MessageClosed,
}

/// A preview the user already quit shouldn't cost another press to reopen.
pub(crate) fn dismiss_preview(ed: &mut Editor, from: BufferId, reason: PreviewEnd) -> bool {
    let Some(b) = ed.ext.get::<GitState>().and_then(|state| {
        state
            .buffers
            .iter()
            .copied()
            .find(|&b| ui_buffer(ed, b).is_some_and(|git| git.preview_for == Some(from)))
    }) else {
        return false;
    };
    let opening = ui_buffer(ed, b)
        .and_then(|git| git.opening.as_ref())
        .is_some_and(|o| !o.visit.quit.is_cancelled());
    abandon_read(ed, b);
    let view = ed.view_showing(b);
    // The edit session has already restored its tab or passed it to a newer
    // client. Only an explicit toggle can restore the pre-preview layout.
    if let Some(view) = view
        && (matches!(reason, PreviewEnd::MessageClosed) || !restore_saved(ed, b, view))
    {
        let _ = ops::quit(ed, view);
    }
    ed.flush(b);
    // Rendering advances the version too. Keep any changes made since that render.
    if ed.buffers.get(b).is_some_and(|buf| {
        *buf.props.kind == *kind::GIT
            && buf.file.is_none()
            && buf.ext.get::<crate::extras::BufferLock>().is_none()
            && (!buf.modified()
                || buf
                    .ext
                    .get::<SectionState>()
                    .is_some_and(|s| s.version() == buf.version()))
    }) && !crate::diff_edit::has_edits(ed, b)
    {
        ed.kill_buffer(b);
    } else if let Some(git) = ui_buffer_mut(ed, b) {
        git.preview_for = None;
        git.saved.clear();
    }
    opening || view.is_some()
}

pub(crate) fn is_patch_view(mode: &str) -> bool {
    matches!(
        mode,
        revision::REVISION_MODE | diff_buffer::DIFF_MODE | stash::STASH_MODE
    )
}

pub(crate) const DIFF_LOADING: &str = "The diff is still loading";

/// Navigation and copying can use the visible rows. A write must not take
/// operands from a window we are leaving or a patch about to be replaced.
pub(crate) fn require_current_rows(ed: &Editor, b: BufferId) -> CmdResult {
    let leaving = ReadVisit::pending(ed)
        .is_some_and(|visit| visit.how != Visit::Preview && visit.from.1 == b && !visit.quit.is_cancelled());
    if leaving
        || ui_buffer(ed, b).is_some_and(|git| {
            git.opening.is_some() || (is_patch_view(git.view.mode()) && git.view.awaiting_replacement())
        })
    {
        return Err(CmdError::user(DIFF_LOADING));
    }
    Ok(())
}

/// Keep the caller visible until the first document is installed.
pub(crate) fn show_read(cx: &mut Cx<'_>, b: BufferId, how: Visit) -> CmdResult {
    let visit = ReadVisit::begin(cx, how)?;
    show_read_from(cx, b, visit)
}

pub(crate) fn show_read_from(cx: &mut Cx<'_>, b: BufferId, visit: Rc<ReadVisit>) -> CmdResult {
    let ed = cx.editor();
    visit.check(ed)?;
    let (from, how, order, quit) = (visit.from, visit.how, visit.order, visit.quit.clone());
    let git = ui_buffer_mut(ed, b).ok_or(CmdError::Cancelled)?;
    if !git.dirty && !git.rendering && git.opening.is_none() {
        return display_read(cx, b, how);
    }
    let selecting = how != Visit::Preview && from.1 != b && git.view.mode() != crate::log::LOG_SELECT_MODE;
    let preview = git.preview_for.is_some();
    let patch = is_patch_view(git.view.mode());
    let (opened, ready) = oneshot::channel();
    git.opening = Some(Opening {
        visit,
        opened,
        interest: None,
    });
    replace_read(ed, b);

    // A Git page can issue another visit even before the first patch opens.
    // Editable sources and macros need their input delivered to the destination.
    let gate = selecting.then(|| {
        let ed = cx.editor();
        let id = ed.cmdloop.new_invocation();
        let navigate = patch
            && ui_buffer(ed, from.1).is_some()
            && ed
                .buffers
                .get(from.1)
                .is_some_and(|src| src.flags.contains(BufferFlags::READ_ONLY))
            && !ned_core::command::kbd_macro::replay_pending(ed);
        let keys = (!navigate).then(|| {
            cx.gate().hold_until_prompt(
                id,
                "git.visit".into(),
                cx.services().clock.now(),
                Default::default(),
            );
            ned_core::runtime::PendingMenuInput::reserve(cx, id, quit.clone())
        });
        jumps::defer(cx, id);
        (id, keys)
    });
    cx.spawn(TaskScope::Detached, "git-visit", move |core| {
        Box::pin(async move {
            let _interrupt = core.keep_interruptible(&quit);
            let _activity = if preview {
                RunningActivity::begin_for(&core, "git.preview", "Reading Git diff".to_owned(), Some(&quit))
                    .ok()
            } else {
                None
            };
            let shown = tokio::select! {
                biased;
                result = ready => result.is_ok() && !quit.is_cancelled(),
                () = quit.cancelled() => false,
            };
            let _ = core.update(|cx| {
                if !shown {
                    cancel_opening(cx.editor(), b, order);
                }
                if let Some((id, keys)) = gate {
                    let ed = cx.editor();
                    let dest = target::selected_window(ed)
                        .filter(|&v| shown && ned_core::view::buffer_of(ed, v).ok() == Some(b));
                    jumps::finish_deferred(ed, id, dest);
                    if let Some(keys) = keys {
                        if dest.is_some() {
                            keys.opened();
                        } else {
                            ned_core::command::kbd_macro::stop_replay(cx);
                        }
                        cx.gate().finish(id);
                    }
                }
            });
        })
    });
    Ok(())
}

fn invalidate_render(ed: &mut Editor, b: BufferId) {
    if let Some((generation, _)) = provider::begin(ed, b) {
        provider::end(ed, b, generation);
    }
}

/// A build already running may have read the previous query. Ordinary batches
/// of the same query only need to request the next render.
pub(crate) fn replace_read(ed: &mut Editor, b: BufferId) {
    if provider::current(ed, b)
        .and_then(|g| provider::token(ed, b, g))
        .is_some()
    {
        invalidate_render(ed, b);
    }
    request_render(ed, b);
}

fn cancel_opening(ed: &mut Editor, b: BufferId, order: VisitOrder) {
    if ui_buffer(ed, b)
        .and_then(|git| git.opening.as_ref())
        .is_some_and(|o| o.visit.order == order)
    {
        abandon_read(ed, b);
    }
}

pub(crate) fn abandon_read(ed: &mut Editor, b: BufferId) {
    let Some(git) = ui_buffer_mut(ed, b) else { return };
    let Some(opening) = git.opening.take() else { return };
    opening.visit.quit.cancel();
    git.dirty = git.last.is_none();
    if git.shown() && git.last.is_some() {
        // Resume following the installed read, which may itself still be streaming.
        git.wake.notify_one();
    }
    let view = Arc::clone(&git.view);
    if git.rendering {
        invalidate_render(ed, b);
    }
    view.cancel_open(ed, b);
}

fn display_read(cx: &mut Cx<'_>, b: BufferId, how: Visit) -> CmdResult {
    match how {
        Visit::Here => show(cx, b),
        Visit::Other | Visit::Preview => show_other(cx, b, how == Visit::Other),
    }
    .map(drop)
}

/// Save As keeps the buffer and its extensions, even after clearing the modified flag.
pub(crate) fn reusable_report(buffer: &Buffer) -> bool {
    *buffer.props.kind == *kind::GIT && buffer.file.is_none() && !buffer.modified()
}

pub(crate) fn fill_report(cx: &mut Cx<'_>, b: BufferId, text: &str) -> CmdResult {
    let ed = cx.editor();
    ed.flush(b);
    let buffer = ed
        .buffers
        .get(b)
        .filter(|b| reusable_report(b))
        .ok_or(CmdError::Cancelled)?;
    let change = compare::base::moved(
        buffer.text(),
        &Text::from(text),
        buffer.version(),
        &CancelToken::detached(),
    )
    .map_err(|_| CmdError::Cancelled)?;
    if let Some(change) = change {
        compare::base::refill(cx, b, change)?;
    }
    Ok(())
}

pub(crate) fn show_report(
    cx: &mut Cx<'_>,
    name: &str,
    dir: &Path,
    text: &str,
    select: bool,
) -> Result<(BufferId, ViewId), CmdError> {
    let found = cx
        .editor()
        .buffers
        .find_matching(name, |b| b.dir == dir && reusable_report(b));
    let b = match found {
        Some(b) => {
            fill_report(cx, b, text)?;
            b
        }
        None => {
            let spec = BufferSpec {
                history: HistoryPolicy::None,
                ..BufferSpec::new(name, BufferKind::Special)
                    .tool(kind::GIT)
                    .in_dir(dir.to_path_buf())
                    .with_text(Text::from(text))
                    .with_flags(BufferFlags::READ_ONLY)
            };
            let b = cx.editor().create_buffer(spec);
            if let Some(page) = ned_core::mode::named(cx.editor(), "page") {
                activate::set_major(cx, b, page)?;
            }
            b
        }
    };
    bind_tool(cx.editor(), b, dir);
    let caller = target::selected_window(cx.editor());
    let view = show_other(cx, b, select)?;
    if select && let Some(caller) = caller {
        ops::remember_popup_caller(cx.editor(), view, caller);
    }
    Ok((b, view))
}

/// Install the rows already known before revealing a new buffer. Leave refreshes to the follower.
pub(crate) fn first_rows(cx: &mut Cx<'_>, b: BufferId, write: impl FnOnce(&mut SectionWriter, Faces)) {
    let ed = cx.editor();
    ed.flush(b);
    if ed.buffers.get(b).is_some_and(|buf| buf.text().is_empty())
        && let Some(faces) = Faces::of(ed)
    {
        let doc = ned_core::section::SectionDoc::build(|w| write(w, faces));
        let _ = ned_core::section::render_inline(cx, b, doc);
    }
}

pub(crate) fn request_render(ed: &mut Editor, b: BufferId) {
    if let Some(git) = ui_buffer_mut(ed, b) {
        git.dirty = true;
        git.wake.notify_one();
    }
}

pub(crate) fn request_renders(ed: &mut Editor, repo: &RepoHandle) {
    for b in buffers_of(ed, repo) {
        request_render(ed, b);
    }
}

/// Ordered by priority so `max` coalesces events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum News {
    Nothing,
    State,
    Content,
    /// A render was asked for, or events were lost.
    Asked,
    /// A path-limited file read also patches an existing staging buffer.
    FileStatus,
}

/// Status, commit pickers and staging file updates can render while hidden.
async fn follow(core: AsyncCx, b: BufferId, repo: RepoHandle, wake: Rc<Notify>) {
    let clock = Arc::clone(&core.services().clock);
    let mut events = repo.subscribe();
    heard(&core, b, &RepoEvent::LockWarning);
    heard(&core, b, &RepoEvent::InternalJobs);
    // Leave the follower's generation behind until it can apply the combined snapshot.
    let defer = |event: &RepoEvent| {
        matches!(event, RepoEvent::Snapshot { pending, .. } if !pending.is_empty())
            && core
                .read(|r| ui_buffer(r.editor(), b).is_some_and(wait_for_parts))
                .unwrap_or(false)
    };
    loop {
        let Ok(Some(until)) =
            core.read(|r| ui_buffer(r.editor(), b).map(|m| m.waiting.as_ref().map(|w| w.until)))
        else {
            return;
        };
        let expiry = async {
            match until {
                Some(at) => clock.sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let mut news = tokio::select! {
            event = events.recv() => match event {
                Ok(event) if defer(&event) => continue,
                Ok(event) => heard(&core, b, &event),
                Err(RecvError::Lagged(_)) => News::Asked,
                Err(RecvError::Closed) => return,
            },
            () = wake.notified() => News::Asked,
            () = expiry => {
                let _ = core.update(|cx| stop_waiting_of(cx.editor(), b));
                News::Nothing
            }
        };
        while let Ok(event) = events.try_recv() {
            if !defer(&event) {
                news = news.max(heard(&core, b, &event));
            }
        }
        let Ok(Some((render, opening))) = core.update(|cx| settle_news(cx.editor(), b, news)) else {
            return;
        };
        if render {
            let result = provider::refresh(&core, b, Refresh::Watch).await;
            let _ = core.update(|cx| {
                if let Some(git) = ui_buffer_mut(cx.editor(), b) {
                    git.rendering = false;
                    if result.is_err()
                        && let Some(order) = opening
                    {
                        cancel_opening(cx.editor(), b, order);
                    }
                }
            });
        }
    }
}

/// A full scan publishes its parts separately. Wait for the last reply so each header
/// doesn't rebuild the diff or restart its query.
fn wait_for_parts(git: &GitBuffer) -> bool {
    let Some(last) = &git.last else { return false };
    let shows = git.view.scopes();
    if !git.shown() || git.returning || !shows.contains(Scopes::UNSTAGED) || !last.rows_ready(shows) {
        return false;
    }
    let next = git.repo.snapshot();
    let pending = next.pending & shows;
    !pending.is_empty()
        && !next.updating.intersects(shows)
        && next.error_for(shows).is_none()
        && next.busy == last.busy
        && git.waiting.is_none()
        && git.pending.is_empty()
        && next.writes == last.writes
        && next.stash_drop == last.stash_drop
        && next.untracked_removal == last.untracked_removal
        // Each part is either still due or has answered once. Let targeted and overlapping
        // refreshes make progress immediately.
        && next.refreshed(pending) <= last.generation
        && (shows - pending).iter().all(|s| next.refreshed(s) > last.generation)
}

fn settle_news(ed: &mut Editor, b: BufferId, news: News) -> Option<(bool, Option<VisitOrder>)> {
    let git = ui_buffer(ed, b)?;
    let newest = git.repo.snapshot();
    let shows = git.view.scopes();
    let waiting = keep_previous(git.last.as_deref(), &newest, shows, git.returning);
    let changed = match news {
        News::Asked | News::FileStatus => true,
        News::Content | News::State => git.last.as_ref().is_none_or(|last| {
            // Compare repository publications so a state-only event cannot replace streamed rows.
            let shown = git.view.scopes();
            if !same_parts(last, &newest, shown) {
                return true;
            }
            // A menu's sequence check can go pending and finish without changing the document.
            // Only rebuild the stash list if the installed rows were still waiting for it.
            let inputs = Scopes::SEQUENCE | Scopes::STASHES;
            shown.contains(inputs)
                && newest.rows_ready(inputs)
                && !displayed_snapshot(ed, b).unwrap_or(last).rows_ready(inputs)
        }),
        News::Nothing => false,
    };
    let git = ui_buffer_mut(ed, b)?;
    git.dirty |= changed && !waiting;
    let follows = git.foreground()
        || git.hidden_status.is_some()
        || (news == News::FileStatus && git.view.mode() == crate::staging::STAGING_MODE);
    git.rendering = follows && git.dirty;
    let render = (git.rendering, git.opening.as_ref().map(|o| o.visit.order));
    if news >= News::State && !git.dirty && git.last.is_some() {
        // Progress and errors belong to the latest read even while its rows cannot be installed.
        forget_moved_points(ed, b);
        rendered(ed, b, &newest, shows, !waiting);
    }
    Some(render)
}

/// While hidden, another window can refresh just the headers. Keep the old document until
/// the remaining parts have caught up. Visible writes can still show their priority rows first.
fn incomplete(snapshot: &RepoSnapshot, shows: Scopes, returning: bool) -> bool {
    // A failed part retains its previous rows and reports the error in the mode line.
    returning && (snapshot.pending | (snapshot.stale - snapshot.failed)).intersects(shows)
}

/// A running command can block the next scan. Saved files and confirmed deletions can update
/// the displayed listing immediately if no part has been reread since it was built.
fn keep_previous(
    previous: Option<&RepoSnapshot>,
    newest: &RepoSnapshot,
    shows: Scopes,
    returning: bool,
) -> bool {
    if !incomplete(newest, shows, returning) {
        return false;
    }
    previous.is_some_and(|last| {
        // A first listing can grow while still incomplete. After a worktree move the new
        // handle starts with just HEAD and must catch up before replacing visible rows.
        let live = last.live_answers() & shows;
        if live != shows {
            return !newest.live_answers().contains(live)
                || (shows.contains(Scopes::STATUS) && last.untracked_ready && !newest.untracked_ready);
        }
        // A returning status can install file rows while its two reads of HEAD catch up.
        let tip = Scopes::HEADER_REFS | Scopes::LOCAL_COMMITS;
        if shows.contains(tip)
            && newest.live_answers().contains(tip)
            && !incomplete(newest, shows - tip, true)
        {
            return false;
        }
        // Streamed previews can also change rows before a full read advances its generation.
        let local_edit = (shows.contains(Scopes::UNSTAGED) && newest.unstaged_generation > last.generation)
            || (shows.contains(Scopes::STATUS) && newest.untracked_removal > last.generation)
            || (shows.contains(Scopes::STASHES) && newest.stash_drop > last.stash_drop);
        !local_edit || newest.refreshed(shows) > last.generation
    })
}

fn displayed_snapshot(ed: &Editor, b: BufferId) -> Option<&RepoSnapshot> {
    ed.buffers
        .get(b)?
        .ext
        .get::<SectionState>()?
        .data()?
        .downcast_ref()
}

/// The header and local log read HEAD independently. Even after a failed read, use
/// the pair on screen, leaving all other rows and the refresh state up to date.
fn pair_tip(snapshot: &mut Arc<RepoSnapshot>, previous: Option<&RepoSnapshot>) {
    let logs = &snapshot.logs;
    let local = logs.recent.entries.first().or(logs.unmerged.entries.first());
    if let (Some(head), Some(row)) = (&snapshot.refs.head, local)
        && head.oid != row.oid
    {
        let shown = Arc::make_mut(snapshot);
        let logs = Arc::make_mut(&mut shown.logs);
        if let Some(last) =
            previous.filter(|last| last.refs.head.is_some() && last.head.branch == shown.head.branch)
        {
            shown.head = Arc::clone(&last.head);
            Arc::make_mut(&mut shown.refs).head.clone_from(&last.refs.head);
            logs.recent.clone_from(&last.logs.recent);
            logs.unmerged.clone_from(&last.logs.unmerged);
        } else {
            logs.recent = Default::default();
            logs.unmerged = Default::default();
        }
    }
}

/// Events can coalesce while a provider renders. Compare the parts this view will actually display,
/// including projected stash rows whose confirmed refresh generation has not advanced.
fn same_parts(a: &RepoSnapshot, b: &RepoSnapshot, shown: Scopes) -> bool {
    (a.live_answers() & shown) == (b.live_answers() & shown)
        && (a.failed_reads() & shown) == (b.failed_reads() & shown)
        && a.error_for(shown) == b.error_for(shown)
        && a.left_out == b.left_out
        && (!shown.contains(Scopes::STATUS)
            || (a.untracked_ready == b.untracked_ready && a.modules == b.modules))
        && (!shown.contains(Scopes::HEAD) || Arc::ptr_eq(&a.head, &b.head))
        && (!shown.contains(Scopes::STATUS) || Arc::ptr_eq(&a.status, &b.status))
        && (!shown.contains(Scopes::UNSTAGED) || Arc::ptr_eq(&a.unstaged, &b.unstaged))
        && (!shown.contains(Scopes::STAGED) || Arc::ptr_eq(&a.staged, &b.staged))
        && (!shown.intersects(Scopes::REFS) || Arc::ptr_eq(&a.refs, &b.refs))
        && (!shown.intersects(Scopes::LOGS) || Arc::ptr_eq(&a.logs, &b.logs))
        && (!shown.contains(Scopes::STASHES) || Arc::ptr_eq(&a.stashes, &b.stashes))
        && (!shown.contains(Scopes::SEQUENCE) || Arc::ptr_eq(&a.sequence, &b.sequence))
}

fn heard(core: &AsyncCx, b: BufferId, event: &RepoEvent) -> News {
    let news = core.update(|cx| {
        let clock = Arc::clone(&cx.services().clock);
        let ed = cx.editor();
        match event {
            RepoEvent::Snapshot {
                generation, scopes, ..
            } => {
                let git = ui_buffer_mut(ed, b)?;
                git.heard = git.heard.max(*generation);
                let shown = scopes.intersects(git.view.scopes());
                if !git.repo.snapshot().busy {
                    stop_waiting_of(ed, b);
                }
                Some(if shown { News::Content } else { News::State })
            }
            RepoEvent::FileStatus => {
                let git = ui_buffer_mut(ed, b)?;
                git.heard = git.heard.max(git.repo.snapshot().generation);
                Some(if crate::status::is_status_mode(git.view.mode()) {
                    News::FileStatus
                } else if git.view.scopes().intersects(Scopes::STATUS | Scopes::UNSTAGED) {
                    News::Content
                } else {
                    News::Nothing
                })
            }
            RepoEvent::LockWarning => {
                let repo = ui_buffer(ed, b)?.repo.clone();
                while let Some(advice) = repo.take_lock_warning() {
                    ed.messages.push(advice);
                }
                Some(News::Nothing)
            }
            RepoEvent::InternalJobs => {
                let repo = ui_buffer(ed, b)?.repo.clone();
                crate::process_buffer::follow_internal(core, ed, b, &repo);
                update_mode_line(ed, b);
                if ui_buffer(ed, b)?.view.mode() == crate::process_buffer::PROCESS_MODE {
                    request_render(ed, b);
                }
                Some(News::Nothing)
            }
            RepoEvent::Busy { lock, .. } => {
                let name = lock
                    .file_name()
                    .map_or_else(|| lock.to_string_lossy(), |n| n.to_string_lossy());
                let face = Faces::of(ed).map(|f| f.mode_line_error);
                let span = Span::new(format!(" waiting for {name}"), face.as_slice());
                let git = ui_buffer_mut(ed, b)?;
                git.waiting = Some(Waiting {
                    span,
                    until: clock.now() + WAITING_SHOWN,
                });
                update_mode_line(ed, b);
                Some(News::Nothing)
            }
            RepoEvent::Stale { .. }
            | RepoEvent::IndexChanged
            | RepoEvent::RulesChanged
            | RepoEvent::TrustChanged
            | RepoEvent::Progress { .. } => Some(News::Nothing),
        }
    });
    news.ok().flatten().unwrap_or(News::Nothing)
}

fn stop_waiting_of(ed: &mut Editor, b: BufferId) {
    if let Some(git) = ui_buffer_mut(ed, b)
        && git.waiting.take().is_some()
    {
        update_mode_line(ed, b);
    }
}

pub(crate) fn stop_waiting(ed: &mut Editor, repo: &RepoHandle) {
    for b in buffers_of(ed, repo) {
        stop_waiting_of(ed, b);
    }
}

struct ViewProvider;

impl BufferProvider for ViewProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move { render(&cx, buf).await })
    }

    fn describe(&self) -> std::borrow::Cow<'static, str> {
        "git".into()
    }
}

enum Render {
    Waiting(Option<Scopes>),
    Abandoned(Option<CmdError>),
    Stale,
    Applied(Arc<RepoSnapshot>, bool),
}

/// Stream large updates viewport first. Replace a returning buffer's listing in one change.
async fn render(core: &AsyncCx, buf: BufferId) -> CmdResult {
    let (view, repo, generation, hidden, returning, previous, display, opening) = core
        .update(|cx| {
            // Settle the layout before cloning the view so deferred bodies use the same layout.
            crate::side_by_side::settle_layout(cx, buf);
            let ed = cx.editor();
            let generation = provider::current(ed, buf);
            let git = ui_buffer_mut(ed, buf)?;
            git.dirty = false;
            let view = Arc::clone(&git.view);
            let repo = git.repo.clone();
            let opening = git
                .opening
                .as_ref()
                .map(|o| (o.visit.order, o.visit.quit.clone()));
            let hidden = (!git.foreground()).then(|| git.visibility());
            let returning = git.returning;
            // This copy can outlive the deferred drop of git.last in rendered().
            let previous = ned_base::Deferred::new(git.last.clone());
            let refresh = crate::status::is_status_mode(view.mode()) && git.shown() && git.last.is_some();
            let display = refresh.then(|| {
                ed.buffers
                    .get(buf)
                    .and_then(DisplayUpdate::current)
                    .unwrap_or_default()
            });
            view.prepare(ed, buf);
            Some((
                view, repo, generation, hidden, returning, previous, display, opening,
            ))
        })?
        .ok_or_else(|| CmdError::user("Not a git buffer"))?;
    let shows = view.scopes();
    let layout = view.side_by_side();
    let patch = is_patch_view(view.mode());
    let replacing = previous.is_none() || opening.is_some() || view.awaiting_replacement();
    let returning = returning && !(patch && replacing);
    let render = async |priority: Option<Prio>| {
        loop {
            let latest = repo.snapshot();
            let waiting = keep_previous(previous.as_deref(), &latest, shows, returning);
            // Keep the installed patch while the checkout catches up. After a move,
            // querying the new root with the old snapshot would give its model a
            // generation that can outrank subsequent refreshes of the new checkout.
            if waiting && patch {
                return Ok(Render::Waiting(None));
            }
            let snapshot = previous.as_ref().filter(|_| waiting).unwrap_or(&latest);
            // Check the snapshot we will actually build, also on a retry or a
            // direct provider refresh. The stream wakes us when it has rows.
            let required = match view.readiness(&repo, snapshot) {
                Readiness::Waiting => return Ok(Render::Waiting(None)),
                Readiness::Cancelled => return Ok(Render::Abandoned(None)),
                // Replacing an open patch with just its first files would move
                // point off a later file, even if it reappears in the next batch.
                Readiness::Streaming if previous.is_some() && opening.is_none() && replacing => {
                    return Ok(Render::Waiting(None));
                }
                Readiness::Streaming | Readiness::Ready => Scopes::empty(),
                // A refresh of the installed scope can still show provisional
                // rows from a save or a write before the full scan finishes.
                Readiness::Snapshot(scope) if !replacing && snapshot.live_answers().contains(scope) => {
                    Scopes::empty()
                }
                Readiness::Snapshot(scope) => {
                    if snapshot.failed_reads().contains(scope) {
                        // A visit can already have queued a retry of this failure.
                        let error = match repo.ordered_snapshot().await {
                            Ok(now) if !now.failed_reads().contains(scope) => continue,
                            Ok(now) => now.error_for(scope).cloned(),
                            Err(err) => Some(err),
                        };
                        return Ok(Render::Abandoned(error.map(git_error)));
                    }
                    if !snapshot.rows_ready(scope) {
                        return Ok(Render::Waiting(Some(scope)));
                    }
                    scope
                }
            };
            let active = || opening.as_ref().is_none_or(|(_, quit)| !quit.is_cancelled());
            let current = || {
                let now = repo.snapshot();
                active()
                    && now.rows_ready(required)
                    && same_parts(&latest, &now, shows)
                    && keep_previous(previous.as_deref(), &now, shows, returning) == waiting
            };
            let mode = match priority {
                Some(priority) => RenderMode::Prepared {
                    priority,
                    current: &current,
                },
                None => RenderMode::Streaming,
            };
            let mut snapshot = snapshot.for_display();
            if view.mode() == status::STATUS_MODE {
                core.read(|r| pair_tip(&mut snapshot, displayed_snapshot(r.editor(), buf)))?;
            }
            let files = diff_buffer::open_files(core, buf, &repo, &snapshot, view.mode()).await?;
            let build = {
                let view = Arc::clone(&view);
                let repo = repo.clone();
                move |vis| {
                    let mut built = Arc::clone(&snapshot);
                    for file in &files {
                        file.install(&mut built);
                    }
                    let mut w = SectionWriter::with_visibility(vis);
                    let data: Payload = Arc::<RepoSnapshot>::clone(&built);
                    w.data(data).stamp_with(SectionData::stamp);
                    if let Err(err) = view.build(&repo, &built, &mut w) {
                        w.line(&format!("Cannot show the repository: {err}"), None);
                    }
                    w.finish()
                }
            };
            let applying = display.clone();
            let result = render_doc_with_mode(core, buf, generation, mode, build, move |ed| {
                if let Some(update) = &applying
                    && let Some(buffer) = ed.buffers.get_mut(buf)
                {
                    update.begin(buffer);
                }
                forget_moved_points(ed, buf);
                if let Some(on) = layout {
                    crate::side_by_side::before_render(ed, buf, on);
                }
            })
            .await;
            // The follower is awaiting us. A publication during preparation has not yet
            // started a newer provider generation, so retry here using the latest parts.
            if matches!(result, Err(CmdError::Cancelled)) && active() && !current() {
                continue;
            }
            return Ok::<_, CmdError>(match result? {
                Some(_) => Render::Applied(latest, !waiting),
                None => Render::Stale,
            });
        }
    };
    let applied = if let Some(mut visibility) = hidden {
        tokio::select! {
            biased;
            _ = visibility.wait_for(|shown| *shown) => render(Some(Prio::Interactive)).await?,
            result = render(Some(Prio::Background)) => result?,
        }
    } else {
        // Each batch can appear as soon as it has files. Swap its headings, rows and
        // folds together, including when a refresh changes the query in place.
        let prepare = returning || opening.is_some() || (previous.is_some() && patch);
        render(prepare.then_some(Prio::Interactive)).await?
    };
    let (snapshot, installed) = match applied {
        Render::Abandoned(error) => {
            core.update(|cx| {
                let ed = cx.editor();
                if let Some((order, _)) = opening {
                    cancel_opening(ed, buf, order);
                } else {
                    view.cancel_open(ed, buf);
                }
                if let Some(error) = error {
                    ed.report_error("git.diff", &error);
                }
            })?;
            return Ok(());
        }
        Render::Waiting(scope) => {
            core.update(|cx| {
                if let Some(git) = ui_buffer_mut(cx.editor(), buf) {
                    git.dirty = true;
                    // Before the first window opens, a change during the initial
                    // scan would leave its rows stale with no subscriber to read them again.
                    if let Some(scope) = scope
                        && let Some((order, _)) = opening
                        && let Some(pending) = git.opening.as_mut()
                        && pending.visit.order == order
                    {
                        pending.interest.get_or_insert_with(|| repo.interest(scope));
                    }
                }
            })?;
            return Ok(());
        }
        Render::Stale => {
            // Repeated folds or selection changes invalidated the prepared listing.
            core.update(|cx| request_render(cx.editor(), buf))?;
            if opening.is_none() {
                core.idle().await;
            }
            return Ok(());
        }
        Render::Applied(snapshot, installed) => (snapshot, installed),
    };
    core.update(|cx| {
        if let Some(git) = ui_buffer(cx.editor(), buf) {
            let classes = git.ui.comparison_changes(&snapshot);
            if !classes.is_empty() {
                let repo = git.repo.clone();
                crate::process_buffer::comparisons_changed(
                    cx,
                    &repo,
                    classes,
                    &ned_core::editor::Affected::All,
                );
            }
        }
        let ed = cx.editor();
        if let Some((order, _)) = opening {
            let Some(Opening { visit, opened, .. }) =
                ui_buffer_mut(ed, buf).and_then(|git| git.opening.take_if(|o| o.visit.order == order))
            else {
                return;
            };
            if visit.check(ed).is_err() {
                view.cancel_open(ed, buf);
                return;
            }
            if display_read(cx, buf, visit.how).is_ok() && view.query_error().is_none() {
                let _ = opened.send(());
            }
        }
        rendered(cx.editor(), buf, &snapshot, shows, installed);
        if installed && status::is_status_mode(view.mode()) && snapshot.live_answers().contains(shows) {
            visibility::finish_level(cx.editor(), buf);
        }
        if let Some(on) = layout {
            crate::side_by_side::rendered(cx, buf, on);
        }
        if ui_buffer(cx.editor(), buf).is_some_and(|m| m.opening.is_none()) {
            view.rendered(cx, buf);
        }
        crate::diff_look::redecorate(cx, buf);
    })?;
    Ok(())
}

/// A waiting view can report progress and errors while keeping its previous rows.
fn rendered(ed: &mut Editor, buf: BufferId, snapshot: &Arc<RepoSnapshot>, shows: Scopes, installed: bool) {
    ed.flush(buf);
    let Some(git) = ui_buffer_mut(ed, buf) else {
        return;
    };
    let slow = snapshot.updating.intersects(shows);
    let corrected = installed
        && shows.contains(Scopes::STASHES)
        && git.shown()
        && git
            .last
            .as_ref()
            .is_some_and(|s| snapshot.stash_correction > s.stash_correction);
    let echo = git
        .stash_echo
        .take_if(|(write, _)| *write <= snapshot.stash_drop.max(snapshot.writes));
    git.rendered = Rendered {
        generation: snapshot.generation,
        writes: snapshot.writes,
        busy: snapshot.busy,
    };
    let query_error = git.update_query_retry();
    git.failed = snapshot
        .error_for(shows)
        .map(crate::process_buffer::summary)
        .or(query_error);
    git.refreshing = slow;
    // The last reference can own a whole repository's diffs. Free it off the core.
    if installed {
        git.returning = !git.shown()
            || (git.returning && (incomplete(snapshot, shows, true) || git.view.awaiting_replacement()));
        defer_drop(git.last.replace(Arc::clone(snapshot)));
    }
    git.heard = git.heard.max(snapshot.generation);
    let place = !git.placed;
    let before = git.pending.len();
    git.pending
        .retain(|p| p.write > snapshot.writes || p.generation > snapshot.generation);
    if git.pending.len() != before {
        draw_pending(ed, buf);
    }
    if corrected {
        ed.message("The stash list changed during the drop. Showing Git's current list.");
    } else if let Some((_, message)) = echo {
        ed.message(message);
    }
    crate::marks::prune(ed, buf);
    if place {
        place_initial(ed, buf);
    }
    update_mode_line(ed, buf);
}

/// Pair the echo with the first displayed list reflecting the drop. A command invoked outside a stash
/// or status view can report success immediately.
pub(crate) fn echo_stash_drop(ed: &mut Editor, buf: BufferId, write: u64, message: String) {
    if let Some(git) = ui_buffer_mut(ed, buf)
        && git.shown()
        && git.view.scopes().contains(Scopes::STASHES)
    {
        if git.last.as_ref().is_some_and(|s| s.stash_correction >= write) {
            return;
        }
        if git
            .last
            .as_ref()
            .is_none_or(|s| s.stash_drop.max(s.writes) < write)
        {
            git.stash_echo = Some((write, message));
            return;
        }
    }
    ed.message(message);
}

/// Before applying the patch, stop tracking any point the user moved.
fn forget_moved_points(ed: &mut Editor, buf: BufferId) {
    let Some(buffer) = ed.buffers.get(buf) else {
        return;
    };
    // During a stream there is no section start to compare with the user's point.
    if buffer.ext.get::<SectionState>().is_none() {
        return;
    }
    let Some(git) = buffer.ext.get::<GitBuffer>() else {
        return;
    };
    let moved: Vec<usize> = git
        .pending
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            p.point.is_some_and(|point| {
                let start = section_start(ed, buf, point.placed);
                ed.views.get(point.view).is_none_or(|v| {
                    v.buffer != buf || v.sels.region.is_active() || Some(v.sels.primary().head) != start
                })
            })
        })
        .map(|(i, _)| i)
        .collect();
    if let Some(git) = ui_buffer_mut(ed, buf) {
        for i in moved {
            if let Some(pending) = git.pending.get_mut(i) {
                pending.point = None;
            }
        }
    }
}

pub(crate) fn identity(buffer: &Buffer, item: ItemKey) -> Option<u64> {
    let state = buffer.ext.get::<SectionState>()?;
    Some(state.table().get(state.node_of(item)?)?.key)
}

pub(crate) fn section_item(buffer: &Buffer, key: u64) -> Option<ItemKey> {
    let state = buffer.ext.get::<SectionState>()?;
    state.item_of(state.table().find(key)?)
}

fn section_start(ed: &Editor, buf: BufferId, key: u64) -> Option<Pos> {
    let buffer = ed.buffers.get(buf)?;
    buffer.items.range(section_item(buffer, key)?).map(|r| r.start)
}

fn section_starting_at(ed: &Editor, buf: BufferId, p: Pos) -> Option<u64> {
    let buffer = ed.buffers.get(buf)?;
    let (item, _) = section_at(ed, buf, p)?;
    if buffer.items.range(item)?.start != p {
        return None;
    }
    identity(buffer, item)
}

fn target_section(ed: &Editor, buf: BufferId, target: Successor) -> Option<(u64, Pos)> {
    let buffer = ed.buffers.get(buf)?;
    let state = buffer.ext.get::<SectionState>()?;
    let table = state.table();
    let node = match target {
        Successor::Section(key) => table.find(key)?,
        Successor::List(ty) => table
            .get(0)?
            .children
            .iter()
            .copied()
            .find(|&n| table.get(n).is_some_and(|node| &*node.ty == ty))?,
    };
    let key = table.get(node)?.key;
    let start = buffer.items.range(state.item_of(node)?)?.start;
    Some((key, start))
}

/// Place point on the first visible file, or on its list when it is folded.
pub(crate) fn place_initial(ed: &mut Editor, buf: BufferId) {
    ed.flush(buf);
    let Some(buffer) = ed.buffers.get(buf) else { return };
    let Some(state) = buffer.ext.get::<SectionState>() else {
        return;
    };
    let table = state.table();
    let Some(root) = table.get(0) else { return };
    let status = ui_buffer(ed, buf).is_some_and(|m| m.view.mode() == status::STATUS_MODE);
    if status
        && state
            .data()
            .and_then(|data| data.downcast_ref::<RepoSnapshot>())
            .is_some_and(|snapshot| status::initial_file_list(snapshot).is_pending())
    {
        return;
    }
    let mut fallback = None;
    let mut first = None;
    for &n in &root.children {
        let Some(node) = table.get(n) else { continue };
        if matches!(node.ty.as_ref(), "headers" | "error") {
            continue;
        }
        let file_list = matches!(node.ty.as_ref(), "untracked" | "unstaged" | "staged");
        let start = |index| buffer.items.range(state.item_of(index)?).map(|r| r.start);
        fallback = fallback.or_else(|| start(n));
        if !status {
            break;
        }
        if file_list {
            first = if state.hidden(n) {
                start(n)
            } else {
                node.children
                    .first()
                    .and_then(|child| start(*child))
                    .or_else(|| start(n))
            };
            break;
        }
    }
    let first = first.or(fallback);
    let Some(start) = first else {
        return;
    };
    let windows = windows_showing(ed, buf);
    if windows.is_empty() {
        return;
    }
    for view in windows {
        if let Some(v) = ed.views.get_mut(view).filter(|v| v.sels.primary().head == 0) {
            let primary = v.sels.primary_index();
            v.sels.set(primary, Selection::at(start));
        }
    }
    if let Some(git) = ui_buffer_mut(ed, buf) {
        git.placed = true;
    }
}

pub(crate) fn update_mode_lines(ed: &mut Editor, repo: &RepoHandle) {
    let buffers: Vec<_> = ed
        .buffers
        .iter()
        .filter_map(|(b, _)| {
            let owner = mode_line_repo(ed, b)?;
            (owner.paths().worktree == repo.paths().worktree).then_some(b)
        })
        .collect();
    for b in buffers {
        let running = crate::process_buffer::running_label(ed, repo, b);
        show_process(ed, b, running.as_deref());
    }
}

/// Reports and blobs have no sections. Inline blame leaves the file in its editing mode.
fn mode_line_repo(ed: &Editor, b: BufferId) -> Option<RepoHandle> {
    let buffer = ed.buffers.get(b)?;
    if &*buffer.props.kind == kind::GIT {
        return repo_of(ed, b);
    }
    crate::blame::view_repo(ed, b).cloned()
}

pub(crate) fn update_mode_line(ed: &mut Editor, buf: BufferId) {
    let running =
        mode_line_repo(ed, buf).and_then(|repo| crate::process_buffer::running_label(ed, &repo, buf));
    show_process(ed, buf, running.as_deref());
}

/// The repository's job takes precedence over a view's own refresh or blame read.
pub(crate) fn show_process(ed: &mut Editor, buf: BufferId, running: Option<&str>) {
    let git = ui_buffer(ed, buf);
    let shown = running.or(git.is_some_and(|m| m.refreshing).then_some("git status"));
    let mut spans = Vec::new();
    if let Some(label) = shown {
        let face = Faces::of(ed).map(|f| f.mode_line);
        spans.push(Span::new(format!(" {label}"), face.as_slice()));
    } else if git.is_none() && crate::blame::reading(ed, buf) {
        set_running_process(ed, buf, vec![Span::new(" git blame", &[])]);
        return;
    }
    if let Some(git) = git {
        append_status(ed, buf, git, &mut spans);
    }
    if shown.is_some() {
        set_running_process(ed, buf, spans);
    } else {
        set_process(ed, buf, spans);
    }
}

fn append_status(ed: &Editor, buf: BufferId, git: &GitBuffer, spans: &mut Vec<Span>) {
    spans.extend(git.waiting.as_ref().map(|w| w.span.clone()));
    if git.rendered.busy {
        let face = Faces::of(ed).map(|f| f.mode_line_error);
        spans.push(Span::new(" busy", face.as_slice()));
    }
    if !git.refreshing
        && let Some(err) = &git.failed
    {
        let face = Faces::of(ed).map(|f| f.mode_line_error);
        let key = ned_core::keymap::describe::KeyNames::new(ed, buf).key_in(MODE_MAP, "git.refresh");
        let err = err.lines().next().unwrap_or(err).replace('\t', " ");
        let mut message = Span::new(format!(" ✗ {err}"), face.as_slice());
        message.elide = true;
        spans.push(message);
        spans.push(Span::new(format!(" ({key} to retry)"), face.as_slice()));
    }
}

pub fn rescan(repo: &RepoHandle, scopes: Scopes) {
    repo.refresh(scopes);
}

/// Visible buffers acquire foreground interest and catch up on snapshots missed while hidden.
fn sweep(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let epoch = ed.route().load();
    let Some(git_state) = ed.ext.get_mut::<GitState>() else {
        return;
    };
    if git_state.epoch == epoch {
        return;
    }
    git_state.epoch = epoch;
    let focused: SmallVec<[_; 1]> = ed
        .frames
        .iter()
        .filter_map(|(id, f)| f.focused.then_some(id))
        .collect();
    let regained = focused.iter().any(|id| !git_state.focused.contains(id));
    git_state.focused = focused;
    let mut check = FxHashMap::default();
    let buffers = std::mem::take(&mut git_state.buffers);
    // A stash can still be resolving its selector, before it has a destination buffer.
    if let Some(visit) = ReadVisit::pending(ed)
        && visit.check(ed).is_err()
    {
        visit.quit.cancel();
    }
    let previous = buffers.len();
    let mut alive = Vec::with_capacity(buffers.len());
    for b in buffers {
        let shown = is_shown(ed, b);
        let Some(state) = ed.buffers.get_mut(b).and_then(|b| b.ext.get_mut::<GitBuffer>()) else {
            continue;
        };
        state.saved.retain(|&(frame, tab, _)| {
            ed.frames
                .get(frame)
                .is_some_and(|f| f.tabs.iter().any(|t| t.id == tab))
        });
        alive.push(b);
        let shows = state.view.scopes();
        if shown
            && (regained || !state.shown())
            && !shows.is_empty()
            && (state.last.is_some() || !state.repo.snapshot().stale.contains(shows - Scopes::HEAD))
        {
            check
                .entry(state.repo.paths().worktree.clone())
                .or_insert_with(|| state.repo.clone());
        }
        if shown == state.shown() {
            continue;
        }
        state.returning = state.last.is_some()
            && (!shown || state.dirty || state.rendering || incomplete(&state.repo.snapshot(), shows, true));
        state.shown.send_replace(shown);
        state.interest = shown.then(|| state.repo.interest(shows));
        state.update_query_retry();
        if shown && state.dirty {
            state.wake.notify_one();
        }
        if !shown && let Some((_, message)) = state.stash_echo.take() {
            ed.message(message);
        }
    }
    for repo in check.into_values() {
        repo.check_for_changes();
    }
    if alive.len() < previous
        && let Some(git_state) = ed.ext.get::<GitState>()
    {
        let live: FxHashSet<_> = alive
            .iter()
            .filter_map(|&b| ui_buffer(ed, b).map(|git| &git.repo.paths().git_dir))
            .collect();
        for (path, ui) in &git_state.repos {
            if !live.contains(path)
                && let Some(snapshot) = ui.comparison_snapshot.lock().take()
            {
                defer_drop(snapshot);
            }
        }
    }
    if let Some(git_state) = ed.ext.get_mut::<GitState>() {
        git_state.buffers = alive;
    }
}

pub fn waiting_for_lock(ed: &Editor) -> bool {
    ed.ext.get::<GitState>().is_some_and(|state| {
        state
            .buffers
            .iter()
            .any(|&b| ui_buffer(ed, b).is_some_and(|ui| ui.waiting.is_some()))
    })
}

/// Tests and scripts wait for visible views and background status to catch up.
pub fn settled(ed: &Editor) -> bool {
    let Some(git_state) = ed.ext.get::<GitState>() else {
        return true;
    };
    git_state.buffers.iter().all(|&b| {
        ui_buffer(ed, b).is_none_or(|m| {
            let caught_up = m.heard.max(m.rendered.generation) >= m.repo.snapshot().generation;
            (!m.foreground() && m.hidden_status.is_none())
                || (caught_up
                    && !m.dirty
                    && !m.rendering
                    && m.pending.is_empty()
                    && ed.buffers.get(b).and_then(DisplayUpdate::current).is_none())
        })
    })
}

pub fn value_at(ed: &Editor, buffer: BufferId, pos: Pos) -> Option<SectionValue> {
    let (key, section) = section_at(ed, buffer, pos)?;
    let buf = ed.buffers.get(buffer)?;
    if &*section.ty == "stashes" && pos > crate::selection::heading_line(buf, key)?.end {
        return None;
    }
    let item = buf.items.get(key)?;
    let mut value = SectionValue {
        kind: SectionKind::of(&section.ty),
        file: None,
        hunk: None,
        rev: None,
        stash: None,
    };
    let data = SectionData::of(ed, buffer, item);
    match data.as_ref().map(|d| (&d.what, &d.snapshot)) {
        Some((What::Untracked(path), _)) => value.file = Some(PathBuf::from(path.to_os_string())),
        Some((&What::File { change, file }, snapshot)) => value.file = file_path(snapshot, change, file),
        Some((&What::Hunk { change, file, part }, snapshot)) => {
            value.file = file_path(snapshot, change, file);
            if let HunkPart::Hunk(n) = part {
                value.hunk = u32::try_from(n).ok();
            }
        }
        Some((What::Commit(rev), _)) => value.rev = Some(Arc::clone(rev)),
        Some((What::Stash(rev), _)) => {
            value.rev = crate::stash::shown_stash(ed, buffer).or_else(|| Some(Arc::clone(rev)))
        }
        Some((What::List(_) | What::Error, _)) | None => {}
    }
    Some(value)
}

/// Preserve the original bytes. Git paths need not be UTF-8.
fn file_path(snapshot: &RepoSnapshot, change: Change, file: usize) -> Option<PathBuf> {
    let diff = diff_of(snapshot, change)?;
    diff.files.get(file).map(|f| PathBuf::from(f.path.to_os_string()))
}

/// NUL cannot occur in a path, so escaped non-UTF-8 bytes never collide with literal names.
pub(crate) fn path_identity(path: &RepoPath) -> std::borrow::Cow<'_, str> {
    match std::str::from_utf8(path.as_bytes()) {
        Ok(name) => name.into(),
        Err(_) => format!("\0{}", path.as_bytes().escape_ascii()).into(),
    }
}

pub fn diff_of(snapshot: &RepoSnapshot, change: Change) -> Option<&DiffSet> {
    match change {
        Change::Unstaged => Some(&snapshot.unstaged),
        Change::Staged => Some(&snapshot.staged),
        Change::Untracked => None,
    }
}

pub(crate) fn point_in(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(BufferId, Pos), CmdError> {
    let (b, p) = grammar::point(cx, inv).ok_or_else(|| CmdError::user("No buffer"))?;
    if ui_buffer(cx.editor(), b).is_none() {
        return Err(CmdError::user("Not a git buffer"));
    }
    Ok((b, p))
}

pub(crate) fn data_at(ed: &Editor, b: BufferId, p: Pos) -> Option<(ItemKey, SectionData)> {
    let (key, _) = section_at(ed, b, p)?;
    let buffer = ed.buffers.get(b)?;
    let data = SectionData::of(ed, b, buffer.items.get(key)?)?;
    // End still belongs to the heading. The separator after the children does not.
    if matches!(data.what, What::List(_)) && p > crate::selection::heading_line(buffer, key)?.end {
        return None;
    }
    Some((key, data))
}

/// Placeholders must sort above all real write numbers.
fn placeholder(local: u64) -> u64 {
    u64::MAX - local - 1
}

/// Run after the renderer restores selections. A write confirmed between chunks can first move
/// point to its successor here, when the section items are available again.
fn keep_points(ed: &mut Editor, buf: BufferId) {
    let Some(git) = ui_buffer(ed, buf) else {
        return;
    };
    let points: Vec<_> = git
        .pending
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.point.map(|point| (i, point)))
        .collect();
    for (i, point) in points {
        let placed = keep_point(ed, buf, point);
        if let Some(git) = ui_buffer_mut(ed, buf) {
            git.pending[i].point = placed.map(|placed| PendingPoint { placed, ..point });
        }
    }
}

/// A snapshot between write steps can lose the old list before the target appears.
/// Remember the section at point so a later render can still reach the target.
fn keep_point(ed: &mut Editor, buf: BufferId, point: PendingPoint) -> Option<u64> {
    let shown = target_section(ed, buf, point.target)
        .or_else(|| section_start(ed, buf, point.placed).map(|start| (point.placed, start)));
    let Some((key, start)) = shown else {
        let head = ed
            .views
            .get(point.view)
            .filter(|v| v.buffer == buf)?
            .sels
            .primary()
            .head;
        return section_starting_at(ed, buf, head);
    };
    if let Some(v) = ed.views.get_mut(point.view).filter(|v| v.buffer == buf)
        && v.sels.primary().head != start
    {
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(start));
    }
    Some(key)
}

/// Track a command's chosen rows across a stream without fading them before it starts.
/// Aborting the prompt drops the command's reference.
pub(crate) fn preparing(ed: &mut Editor, buf: BufferId, rows: &Rc<[PendingRow]>) {
    if let Some(git) = ui_buffer_mut(ed, buf) {
        git.preparing = Some(Rc::downgrade(rows));
    }
}

/// Dims the sections until the write is reconciled and keeps point where the write put it.
/// Returns the local number that [`pending_ran`] or [`pending_failed`] settles.
pub(crate) fn dim(
    ed: &mut Editor,
    buf: BufferId,
    rows: Rc<[PendingRow]>,
    point: Option<PendingPoint>,
) -> Option<u64> {
    let git = ui_buffer_mut(ed, buf)?;
    git.preparing = None;
    let local = git.next_pending;
    git.next_pending += 1;
    git.pending.push(Pending {
        write: placeholder(local),
        generation: Generation::default(),
        rows,
        point,
    });
    draw_pending(ed, buf);
    Some(local)
}

/// Keep rows dimmed until a snapshot reflects both the write and its filesystem changes.
pub(crate) fn pending_ran(ed: &mut Editor, buf: BufferId, local: u64, write: u64, generation: Generation) {
    let Some(git) = ui_buffer_mut(ed, buf) else {
        return;
    };
    if let Some(pending) = git.pending.iter_mut().find(|p| p.write == placeholder(local)) {
        pending.write = write;
        pending.generation = generation;
    }
    if git.rendered.writes < write || git.rendered.generation < generation {
        return;
    }
    // The render can finish before the write reports success.
    match git.last.clone() {
        Some(last) => {
            let shows = git.view.scopes();
            forget_moved_points(ed, buf);
            rendered(ed, buf, &last, shows, true);
        }
        None => request_render(ed, buf),
    }
}

pub(crate) fn pending_failed(ed: &mut Editor, buf: BufferId, local: u64) {
    let Some(git) = ui_buffer_mut(ed, buf) else {
        return;
    };
    git.pending.retain(|p| p.write != placeholder(local));
    draw_pending(ed, buf);
}

/// A failure clears the fade immediately, even when there is no table to move point by yet.
pub(crate) fn return_point(cx: &mut Cx<'_>, buf: BufferId, view: ViewId, target: SectionTarget) {
    let ed = cx.editor();
    ed.flush(buf);
    let Some(buffer) = ed.buffers.get_mut(buf) else {
        return;
    };
    if buffer.ext.get::<SectionState>().is_none() {
        if let Some(git) = buffer.ext.get_mut::<GitBuffer>() {
            git.return_to = Some((view, target));
        }
    } else if let Some(item) = section_item(buffer, target.id)
        && crate::marks::mark_of(ed, buf, item) == Some(target)
    {
        grammar::goto_item(cx, view, buf, item);
    }
}

impl PendingRow {
    /// Resolve against either the installed items or the ones about to stream in.
    fn range<'a>(
        &self,
        table: &IdentityTable,
        data: Option<&Payload>,
        item: impl FnOnce(u32) -> Option<&'a Item>,
    ) -> Option<Range<Pos>> {
        let target = match self {
            Self::List(ty) => {
                return tops(table)
                    .find(|node| node.ty == *ty)
                    .map(|node| node.range.clone());
            }
            Self::Section(target) => target,
        };
        let n = table.find(target.id)?;
        if let Some(expected) = target.witness {
            let snapshot = SectionData::snapshot(data?)?;
            if crate::marks::witness(&snapshot, What::of(item(n)?)?)? != expected {
                return None;
            }
        }
        Some(table.get(n)?.range.clone())
    }

    fn installed(&self, buffer: &Buffer, state: &SectionState) -> Option<Range<Pos>> {
        self.range(state.table(), state.data(), |n| {
            buffer.items.get(state.item_of(n)?)
        })
    }
}

/// A viewport-first stream can show disconnected pieces of one section.
#[derive(Default)]
struct StreamedRange {
    shown: SmallVec<[Range<Pos>; 2]>,
    incoming: Option<Range<Pos>>,
}

impl StreamedRange {
    fn replace(&mut self, old: &Range<Pos>, source: &Range<Pos>) {
        let mut shown: SmallVec<[Range<Pos>; 2]> = SmallVec::new();
        for r in &self.shown {
            if r.start < old.start {
                shown.push(r.start..r.end.min(old.start));
            }
        }
        if let Some(r) = &self.incoming {
            let start = r.start.max(source.start);
            let end = r.end.min(source.end);
            if start < end {
                shown.push(old.start + (start - source.start)..old.start + (end - source.start));
            }
        }
        let shift = |at| old.start + source.len() + (at - old.end);
        for r in &self.shown {
            if r.end > old.end {
                shown.push(shift(r.start.max(old.end))..shift(r.end));
            }
        }
        shown.dedup_by(|right, left| {
            if left.end != right.start {
                return false;
            }
            left.end = right.end;
            true
        });
        self.shown = shown;
    }
}

/// During an interrupted stream the next render starts from the pieces already shown.
#[derive(Default)]
struct StreamedRows(FxHashMap<PendingRow, StreamedRange>);

fn tops(table: &IdentityTable) -> impl Iterator<Item = &ned_core::section::Node> {
    table
        .get(0)
        .into_iter()
        .flat_map(|root| &root.children)
        .filter_map(|&n| table.get(n))
}

fn begin_stream(
    buffer: &mut Buffer,
    table: &IdentityTable,
    items: &[(Range<Pos>, Item)],
    data: Option<&Payload>,
) {
    let mut rows = buffer.ext.remove::<StreamedRows>().unwrap_or_default();
    let Some(git) = buffer.ext.get::<GitBuffer>() else {
        return;
    };
    let state = buffer.ext.get::<SectionState>();
    let preparing = git.preparing.as_ref().and_then(std::rc::Weak::upgrade);
    let pending = git.pending.iter().flat_map(|p| p.rows.iter());
    for row in pending.chain(preparing.as_deref().unwrap_or_default()) {
        rows.0.entry(row.clone()).or_default();
    }
    // A whole-list command needs no item at point and can start between chunks.
    if git.view.scopes().intersects(Scopes::UNSTAGED | Scopes::STAGED) {
        for node in state.into_iter().flat_map(|s| tops(s.table())).chain(tops(table)) {
            if matches!(&*node.ty, "unstaged" | "staged" | "untracked") {
                rows.0.entry(PendingRow::List(Arc::clone(&node.ty))).or_default();
            }
        }
    }
    for (row, range) in &mut rows.0 {
        if let Some(state) = state {
            range.shown = row.installed(buffer, state).into_iter().collect();
        }
        range.incoming = row.range(table, data, |n| Some(&items.get(table.get(n)?.item? as usize)?.1));
    }
    buffer.ext.insert(rows);
}

fn paint_sections(cx: &mut Cx<'_>, buf: BufferId, stage: Paint<'_>) {
    let Some(buffer) = cx.editor().buffers.get_mut(buf) else {
        return;
    };
    match stage {
        Paint::Begin { table, items, data } => return begin_stream(buffer, table, items, data),
        Paint::Chunk { old, source, heading } => {
            if let Some(rows) = buffer.ext.get_mut::<StreamedRows>() {
                for row in rows.0.values_mut() {
                    if let Some(heading) = &heading {
                        row.replace(&(old.start - heading.len()..old.start), heading);
                    }
                    row.replace(&old, &source);
                }
            }
        }
        Paint::Installed => {
            buffer.ext.remove::<StreamedRows>();
            keep_points(cx.editor(), buf);
            if let Some(git) = ui_buffer_mut(cx.editor(), buf)
                && let Some((view, target)) = git.return_to.take()
            {
                return_point(cx, buf, view, target);
            }
        }
    }
    if ui_buffer(cx.editor(), buf).is_some_and(|m| !m.pending.is_empty()) {
        draw_pending(cx.editor(), buf);
    }
}

fn draw_pending(ed: &mut Editor, buf: BufferId) {
    let Some(ns) = ed.reg.namespaces.id(PENDING_NAMESPACE) else {
        return;
    };
    let Some(buffer) = ed.buffers.get_mut(buf) else {
        return;
    };
    let Some(git) = buffer.ext.get::<GitBuffer>() else {
        return;
    };
    let mut fades = Vec::new();
    let mut fade = |range| fades.push(crate::status_look::decoration(range, DecorKind::LineFade, 0));
    let targets = git.pending.iter().flat_map(|p| p.rows.iter());
    if let Some(state) = buffer.ext.get::<SectionState>() {
        targets
            .filter_map(|row| row.installed(buffer, state))
            .for_each(fade);
    } else if let Some(rows) = buffer.ext.get::<StreamedRows>() {
        for range in targets.filter_map(|target| rows.0.get(target)) {
            range.shown.iter().cloned().for_each(&mut fade);
        }
    }
    buffer.derived().decor.replace(ns, None, fades);
}

fn refresh_command(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (b, _) = point_in(cx, inv)?;
    let ed = cx.editor();
    let git = ui_buffer(ed, b).ok_or_else(|| CmdError::user("Not a git buffer"))?;
    let (repo, scopes) = (git.repo.clone(), git.view.scopes());
    let view = Arc::clone(&git.view);
    if git.ui.set_error(None) {
        request_renders(ed, &repo);
    }
    // Views without snapshot scopes get no refresh event to trigger a render.
    if crate::cherry::is_cherry_buffer(ed, b) {
        crate::cherry::refresh(cx, b, repo);
    } else if scopes.is_empty() {
        request_render(ed, b);
    } else {
        view.retry_queries(cx, b, &repo);
        crate::process_buffer::refresh_from_user(&cx.core(), &repo, scopes);
    }
    Ok(())
}

fn quit_command(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (b, _) = point_in(cx, inv)?;
    let ed = cx.editor();
    if restore_saved(ed, b, inv.view) {
        if ops::quit_kills(cx, b) && cx.editor().view_showing(b).is_none() {
            cx.editor().kill_buffer(b);
        }
        return Ok(());
    }
    ops::quit_window(cx, inv.view, false).map_err(|err| CmdError::user(err.to_string()))
}

fn quit_kill(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (b, _) = point_in(cx, inv)?;
    quit_killing(cx, inv, b, vec![b])
}

fn quit_kill_all(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (b, _) = point_in(cx, inv)?;
    let ed = cx.editor();
    let doomed = ui_buffer(ed, b).map_or_else(|| vec![b], |m| buffers_of(ed, &m.repo));
    quit_killing(cx, inv, b, doomed)
}

fn quit_killing(cx: &mut Cx<'_>, inv: &Invocation, b: BufferId, doomed: Vec<BufferId>) -> CmdResult {
    let ed = cx.editor();
    if !restore_saved(ed, b, inv.view) {
        // The window's quit fails only where no window can go; the kill below still replaces the buffer.
        ops::quit(cx.editor(), inv.view).ok();
    }
    let ed = cx.editor();
    for b in doomed {
        ed.kill_buffer(b);
    }
    Ok(())
}

pub(crate) fn restore_saved(ed: &mut Editor, b: BufferId, view: ViewId) -> bool {
    let Some(loc) = ops::locate(ed, view) else {
        return false;
    };
    let frame = &ed.frames[loc.frame];
    let tab = frame.tabs[loc.tab].id;
    let current = frame.current == loc.tab;
    let caller = ui_buffer(ed, b)
        .and_then(|git| git.preview_for)
        .and_then(|from| target::shown_in(ed, &frame.tabs[loc.tab], from));
    let Some((_, _, config)) = ui_buffer_mut(ed, b).and_then(|git| {
        let at = git
            .saved
            .iter()
            .position(|&(f, t, _)| (f, t) == (loc.frame, tab))?;
        Some(git.saved.swap_remove(at))
    }) else {
        return false;
    };
    // The user may have typed or moved point while the preview was visible.
    let place = caller.and_then(|v| SavedPlace::capture(ed, v).map(|place| (v, place)));
    let restored = if current {
        config::restore_current(ed, loc.frame, &config)
    } else {
        config::restore(ed, loc.frame, loc.tab, &config)
    };
    if restored && let Some((v, place)) = place {
        let _ = place.restore(ed, v);
    }
    restored
}

fn section_command(cx: &mut Cx<'_>, inv: &Invocation, args: &Args, name: &str) -> CmdResult {
    let commands = &cx.editor().reg.commands;
    let run = commands
        .id(name)
        .and_then(|id| commands.get(id))
        .and_then(|def| match def.handler {
            Handler::Sync(run) => Some(run),
            _ => None,
        })
        .ok_or_else(|| CmdError::user(format!("{name} is not defined")))?;
    run(cx, inv, args)
}

fn section_next(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    section_command(cx, inv, args, "section.forward")
}

fn section_previous(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    section_command(cx, inv, args, "section.backward")
}

/// Yield between batches to keep the core responsive when folding thousands of sections.
const LEVEL_BATCH: usize = 4096;

/// Opening a deferred body can reveal more sections that need the same level applied.
async fn show_level(core: AsyncCx, inv: Invocation, level: u8) -> CmdResult {
    let (b, opening) = core.update(|cx| {
        let (b, p) = point_in(cx, &inv)?;
        up_to_level(cx, inv.view, b, p, level);
        let ed = cx.editor();
        let opening = ui_buffer(ed, b).is_some_and(|git| {
            status::is_status_mode(git.view.mode())
                && git
                    .last
                    .as_ref()
                    .is_none_or(|s| !s.live_answers().contains(git.view.scopes()))
        });
        if opening {
            visibility::begin_level(ed, b, level);
        }
        Ok::<_, CmdError>((b, opening))
    })??;
    for pass in 0..level {
        // Supersede a render that may already be preparing newly arrived sections.
        let mut load = opening && pass == 0;
        loop {
            let (left, loaded) = core.update(|cx| apply_level(cx.editor(), b, level, LEVEL_BATCH))??;
            load |= loaded;
            if left == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        if !load {
            break;
        }
        provider::refresh(&core, b, Refresh::User).await?;
    }
    Ok(())
}

/// Move point to the ancestor before folding would hide it.
fn up_to_level(cx: &mut Cx<'_>, view: ViewId, b: BufferId, p: Pos, level: u8) {
    let ed = cx.editor();
    let Some((start, _)) = section_at(ed, b, p) else {
        return;
    };
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let mut at = start;
    while let Some(item) = buffer.items.get(at)
        && matches!(item.kind, ItemKind::Section { depth } if depth > level)
        && let Some(parent) = item.parent
    {
        at = parent;
    }
    if at != start {
        grammar::goto_item(cx, view, b, at);
    }
}

/// Return the remaining change count and whether a deferred body needs rendering.
fn apply_level(ed: &mut Editor, b: BufferId, level: u8, limit: usize) -> Result<(usize, bool), CmdError> {
    let changes: Vec<(ItemKey, bool)> = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<SectionState>())
        .map(|state| {
            let table = state.table();
            let mut changes = Vec::new();
            // Parents come before their children, so each subtree is drawn once more at most.
            let mut stack: Vec<u32> = table
                .get(0)
                .map_or_else(Vec::new, |root| root.children.iter().rev().copied().collect());
            while let Some(node) = stack.pop() {
                let Some(n) = table.get(node) else {
                    continue;
                };
                let hidden = n.depth >= level;
                if state.hidden(node) != hidden
                    && let Some(item) = state.item_of(node)
                {
                    changes.push((item, hidden));
                }
                if !hidden {
                    stack.extend(n.children.iter().rev().copied());
                }
            }
            changes
        })
        .unwrap_or_default();
    let left = changes.len().saturating_sub(limit);
    // Batching the changes lets `set_hidden_many` update the section flags in one document walk.
    let now = &changes[..changes.len().min(limit)];
    let load = !now.is_empty() && visibility::set_hidden_many(ed, b, now)? == Toggled::Load;
    Ok((left, load))
}

fn level_command(level: u8) -> AsyncRun {
    match level {
        1 => |core, inv, _| Box::pin(show_level(core, inv, 1)),
        2 => |core, inv, _| Box::pin(show_level(core, inv, 2)),
        3 => |core, inv, _| Box::pin(show_level(core, inv, 3)),
        _ => |core, inv, _| Box::pin(show_level(core, inv, 4)),
    }
}

async fn visit(core: AsyncCx, inv: Invocation, how: Visit) -> CmdResult {
    visit_place(core, inv, how, false).await
}

async fn visit_worktree(core: AsyncCx, inv: Invocation) -> CmdResult {
    visit_place(core, inv, Visit::Here, true).await
}

async fn visit_place(core: AsyncCx, inv: Invocation, how: Visit, worktree: bool) -> CmdResult {
    let (order, b, key, ty, data, value, place) = core.update(|cx| {
        let (b, p) = point_in(cx, &inv)?;
        let ed = cx.editor();
        let (key, section) = section_at(ed, b, p).ok_or_else(|| CmdError::user("Nothing to visit here"))?;
        let data = data_at(ed, b, p).map(|(_, d)| d);
        let mut value = value_at(ed, b, p);
        if let (Some(data), Some(value)) = (&data, &mut value)
            && stash::droppable(&data.what)
        {
            value.stash = stash::detail(ed, b)
                .or_else(|| stash::from_snapshot(data).cloned())
                .map(Box::new);
            value.rev = value.stash.as_ref().map(|entry| Arc::from(entry.oid.as_str()));
        }
        // Both staged listings carry the displayed file status, including deletions.
        // Live hunks still need the model visitor to map their lines.
        let staged_file = match data.as_ref().map(|d| &d.what) {
            Some(What::File {
                change: Change::Staged,
                file,
            }) => Some(*file),
            _ => None,
        };
        let place = data
            .as_ref()
            .filter(|_| worktree || staged_file.is_some() || diff_buffer::live_query(ed, b).is_none())
            .and_then(|d| place(ed, b, p, key, d, worktree))
            .or_else(|| {
                if worktree {
                    return diff_buffer::worktree_target(ed, b, p, key).map(Place::Worktree);
                }
                let (path, rev, line) = diff_buffer::plain_position(ed, b, p, key)?;
                Some(Place::Blob(Blob {
                    path,
                    rev,
                    line,
                    old: false,
                }))
            });
        let order = VisitOrder::begin(ed);
        let place = match (worktree, &*section.ty, staged_file) {
            (false, "stat-file", Some(file)) => Some(Place::Heading(file)),
            _ => place,
        };
        Ok::<_, CmdError>((order, b, key, section.ty, data, value, place))
    })??;
    if let Some(place) = place {
        let target = match place {
            Place::Heading(file) => return diff_buffer::goto_file(&core, b, file),
            Place::Worktree(target) => target,
            Place::Blob(Blob { path, rev, line, .. }) if worktree => {
                let repo = core
                    .read(|r| repo_of(r.editor(), b))?
                    .ok_or_else(|| CmdError::user("Not a git buffer"))?;
                let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
                let paths = (&path, &path);
                let line =
                    revision::line_at(&repo, &rev, revision::WORKTREE, paths, line - 1, quit.clone()).await;
                quit.check()?;
                location(FileRef::Path(path.under(&repo.paths().worktree)), line + 1)
            }
            Place::Blob(blob) => {
                core.read(|r| crate::process_buffer::require_idle(r.editor(), b))??;
                blob_location(&core, order, b, blob).await?
            }
        };
        return visit_target(&core, order, b, key, target, how).await;
    }
    if worktree {
        return Err(CmdError::Cancelled);
    }
    if data.is_some_and(|d| d.what == What::Error) {
        return core.update(|cx| {
            let repo = ui_buffer(cx.editor(), b).map(|m| m.repo.clone());
            let repo = repo.ok_or_else(|| CmdError::user("Not a git buffer"))?;
            crate::process_buffer::show(cx, &repo).map(drop)
        })?;
    }
    let visitor = core.read(|r| {
        r.editor()
            .ext
            .get::<GitState>()
            .and_then(|m| m.visitors.get(&ty).cloned())
    })?;
    match (visitor, value) {
        (Some(visitor), Some(value)) => {
            // A submodule visit opens a different worktree.
            if &*ty != "module" {
                core.read(|r| crate::process_buffer::require_idle(r.editor(), b))??;
            }
            visitor(core.clone(), b, value, how).await
        }
        _ => Err(CmdError::user("Nothing to visit here")),
    }
}

/// A slow lookup mustn't redirect a later visit to the same section.
pub(crate) async fn visit_target(
    core: &AsyncCx,
    order: VisitOrder,
    b: BufferId,
    key: ItemKey,
    target: Target,
    how: Visit,
) -> CmdResult {
    let (flash, origin) = core.update(|cx| {
        let ed = cx.editor();
        order.check(ed)?;
        let origin = if how != Visit::Preview
            && let Target::Location {
                file: FileRef::Buffer(blob),
                ..
            } = &target
            && revision::blob_request(ed, *blob).is_some()
            && let Some(view) = target::selected_window(ed)
            && let Some(place) = ned_core::view::history::SavedPlace::capture(ed, view)
            && place.buffer == b
        {
            Some((*blob, view, place))
        } else {
            None
        };
        if let Some(item) = ed.buffers.get_mut(b).and_then(|buffer| buffer.items.get_mut(key)) {
            item.target = Some(target);
        }
        Ok::<_, CmdError>((visit_flash(ed, b), origin))
    })??;
    let shown = target::visit_target_flashing(core, b, key, how, flash).await?;
    if let Some((blob, from, place)) = origin {
        core.update(|cx| {
            if let Some(view) = cx.editor().views.get_mut(shown).filter(|v| v.buffer == blob) {
                view.quit_to = Some((from, place));
            }
        })?;
    }
    Ok(())
}

fn visit_flash(ed: &Editor, b: BufferId) -> Flash {
    match opt(ed, VISIT_HIGHLIGHT, b, ViewId::default()) {
        VisitHighlight::Nothing => Flash::Never,
        VisitHighlight::Flash => Flash::Always,
    }
}

enum Place {
    Heading(usize),
    Worktree(Target),
    Blob(Blob),
}

struct Blob {
    path: RepoPath,
    /// The side to read, before resolving whether the index is identical to HEAD.
    rev: Arc<str>,
    old: bool,
    /// The line, from 1.
    line: u32,
}

/// File headings, mode changes and renames have no line number. Preserve point in an open file.
fn place(
    ed: &Editor,
    b: BufferId,
    p: Pos,
    key: ItemKey,
    data: &SectionData,
    visit_worktree: bool,
) -> Option<Place> {
    let snapshot = &data.snapshot;
    let worktree = &ui_buffer(ed, b)?.repo.paths().worktree;
    let target = match data.what {
        What::Commit(_) if visit_worktree => {
            let [file] = crate::log::files_of(ed, b)? else {
                return None;
            };
            file_target(ed, file.under(worktree))
        }
        What::Untracked(ref path) if path.is_dir() => Target::Dir(path.under(worktree)),
        What::Untracked(ref path) => file_target(ed, path.under(worktree)),
        What::File { change, file }
        | What::Hunk {
            change,
            file,
            part: HunkPart::Modes | HunkPart::Rename,
        } => {
            let diff = diff_of(snapshot, change)?.files.get(file)?;
            let from = matches!(
                data.what,
                What::Hunk {
                    part: HunkPart::Rename,
                    ..
                }
            ) && hunk_row(ed, b, key, p)?.unified == 0;
            let staged = change == Change::Staged && ui_buffer(ed, b)?.view.mode() == diff_buffer::DIFF_MODE;
            if !visit_worktree && (from || staged) {
                let old = from || diff.status == FileStatus::Deleted;
                return Some(side(worktree, change, diff, old, 1));
            }
            file_target(ed, diff.path.under(worktree))
        }
        What::Hunk {
            change,
            file,
            part: HunkPart::Hunk(n),
        } => {
            let diff = diff_of(snapshot, change)?.files.get(file)?;
            let hunk = diff.hunks.get(n)?;
            let row = hunk_row(ed, b, key, p)?;
            let (mut old, mut line) = if visit_worktree {
                hunk_line(diff, hunk, row.unified)
            } else {
                row.position(diff, hunk)
            };
            if visit_worktree && old {
                // After rm --cached the file can still be on disk, with no index lines to map through.
                if diff.status == FileStatus::Deleted {
                    return Some(Place::Worktree(location(
                        FileRef::Path(diff.path.under(worktree)),
                        line,
                    )));
                }
                // Cross a rename and a replacement in the displayed patch before leaving the index.
                if let Some((from, to)) = diff
                    .changes(hunk)
                    .into_iter()
                    .find(|(from, _)| from.contains(&line))
                {
                    line = to.start + (line - from.start).min(to.end.saturating_sub(to.start + 1));
                }
                old = false;
            }
            return Some(side(worktree, change, diff, old, line.max(1)));
        }
        _ => return None,
    };
    Some(Place::Worktree(target))
}

/// A context row has one unified offset but two possible destinations.
pub(crate) struct HunkRow {
    /// Zero is the hunk heading.
    pub unified: u32,
    /// Old side and line number under point in a paired body.
    pub paired: Option<(bool, u32)>,
}

impl HunkRow {
    fn position(&self, diff: &FileDiff, hunk: &Hunk) -> (bool, u32) {
        self.paired.unwrap_or_else(|| hunk_line(diff, hunk, self.unified))
    }
}

pub(crate) fn hunk_row(ed: &Editor, b: BufferId, key: ItemKey, p: Pos) -> Option<HunkRow> {
    if let Some((old, half)) = crate::split::body_line_at(ed, b, key, p) {
        return Some(HunkRow {
            unified: half.body + 1,
            paired: Some((old, half.number)),
        });
    }
    let buffer = ed.buffers.get(b)?;
    let text = buffer.text();
    let start = buffer.items.range(key)?.start;
    Some(HunkRow {
        unified: text.line_of(p).saturating_sub(text.line_of(start)),
        paired: None,
    })
}

pub(crate) struct HunkPosition {
    pub file: RepoPath,
    pub rev: Arc<str>,
    pub line: u32,
    /// The selected side of the patch, possibly abbreviated.
    pub blob: Option<String>,
    pub head: Option<String>,
}

/// Context has two line numbers in paired hunks. Use the column under point, or
/// the facing column on a filler. Unified context belongs to the new side.
pub(crate) fn hunk_line_at(ed: &Editor, b: BufferId, p: Pos) -> Option<HunkPosition> {
    use crate::split::HunkSource;

    let (key, section) = section_at(ed, b, p)?;
    if &*section.ty != "hunk" {
        return None;
    }
    let Some((source, index)) = HunkSource::of(ed, b, key) else {
        let (file, rev, line) = diff_buffer::plain_position(ed, b, p, key)?;
        return Some(HunkPosition {
            file,
            rev,
            line,
            blob: None,
            head: None,
        });
    };
    let buffer = ed.buffers.get(b)?;
    let diff = source.diff()?;
    let hunk = diff.hunks.get(index)?;
    let (old, line) = hunk_row(ed, b, key, p)?.position(diff, hunk);
    let (path, rev, head) = match &source {
        HunkSource::Snapshot { snapshot, change, .. } => {
            let (path, rev) = status_side(*change, diff, old);
            let rev = if rev == "HEAD" {
                snapshot.head.oid.as_deref()?
            } else {
                rev
            };
            (path, Arc::from(rev), snapshot.head.oid.clone())
        }
        HunkSource::Model(_) => {
            let model = ModelItem::of(ed, b, buffer.items.get(key)?)?.model;
            if diff_buffer::compares_files(model.source()) {
                return None;
            }
            let query = diff_buffer::query_at(ed, b, key);
            let path = diff.orig.as_ref().filter(|_| old).unwrap_or(&diff.path);
            (
                path,
                Arc::from(diff_buffer::side_revision(model.source(), query.as_ref(), old)),
                None,
            )
        }
    };
    let (left, right) = ned_git::diff_model::blob_ids(diff);
    Some(HunkPosition {
        file: path.clone(),
        rev,
        line: line.max(1),
        blob: if old { left } else { right },
        head,
    })
}

fn status_side(change: Change, diff: &FileDiff, old: bool) -> (&RepoPath, &'static str) {
    let old_path = diff.orig.as_ref().unwrap_or(&diff.path);
    match (change, old) {
        (Change::Unstaged | Change::Untracked, false) => (&diff.path, revision::WORKTREE),
        (Change::Staged, false) => (&diff.path, revision::INDEX),
        (Change::Staged, true) => (old_path, "HEAD"),
        (Change::Unstaged | Change::Untracked, true) => (old_path, revision::INDEX),
    }
}

fn side(worktree: &Path, change: Change, diff: &FileDiff, old: bool, line: u32) -> Place {
    let (path, rev) = status_side(change, diff, old);
    if rev == revision::WORKTREE {
        return Place::Worktree(location(FileRef::Path(path.under(worktree)), line));
    }
    Place::Blob(Blob {
        path: path.clone(),
        rev: Arc::from(rev),
        old,
        line,
    })
}

/// Return the display name and Git operand. On the old side of an unstaged change,
/// use `HEAD` when its blob matches the index.
pub(crate) async fn blob_side(
    repo: &RepoHandle,
    rev: &str,
    path: &RepoPath,
    old: bool,
) -> Result<(Arc<str>, String), CmdError> {
    let snapshot = if old && rev == revision::INDEX {
        repo.ordered_snapshot().await.map_err(git_error)?
    } else {
        repo.snapshot()
    };
    let index = || (Arc::from(revision::INDEX), revision::INDEX.to_owned());
    let head = || match snapshot.head.oid.as_deref() {
        Some(oid) => (Arc::from(status::short_oid(oid)), oid.to_owned()),
        None => index(),
    };
    Ok(match rev {
        "HEAD" => head(),
        "{index}" if old && snapshot.index_matches_head(path) => head(),
        "{index}" => index(),
        _ => (revision::shown_name(rev), rev.to_owned()),
    })
}

/// A submodule has no file blob to display, so visit its directory.
async fn blob_location(
    core: &AsyncCx,
    order: VisitOrder,
    b: BufferId,
    blob: Blob,
) -> Result<Target, CmdError> {
    let repo = core
        .read(|r| repo_of(r.editor(), b))?
        .ok_or_else(|| CmdError::user("Not a git buffer"))?;
    // Quit must also interrupt the wait for the index before the blob read begins.
    let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
    let (name, rev) = tokio::select! {
        biased;
        () = quit.cancelled() => return Err(CmdError::Cancelled),
        side = blob_side(&repo, &blob.rev, &blob.path, blob.old) => side?,
    };
    let version = FileVersion {
        repo: &repo,
        path: &blob.path,
        name: &name,
        key: &rev,
        rev: &rev,
        purpose: Purpose::Visit,
        reader: None,
    };
    let shown = revision::show_version(core, order, version, &quit, async || {
        revision::read_blob(&repo, &rev, &blob.path, quit.clone()).await
    })
    .await?;
    match shown {
        Some((buffer, _)) => Ok(location(FileRef::Buffer(buffer), blob.line)),
        None => revision::module_dir(core, &repo, &name, &blob.path)
            .await
            .map(Target::Dir),
    }
}

pub(crate) fn file_target(ed: &Editor, path: PathBuf) -> Target {
    match ed.buffers.visiting(&path) {
        Some(buffer) => Target::Buffer(buffer),
        None => location(FileRef::Path(path), 1),
    }
}

pub(crate) fn location(file: FileRef, line: u32) -> Target {
    Target::Location {
        file,
        at: LocPos::LineCol {
            line: line.max(1),
            col: 0,
            unit: ColumnUnit::Byte,
        },
        end: None,
    }
}

/// Removed rows visit the old side except in combined diffs, where they visit the next result line.
fn hunk_line(diff: &FileDiff, hunk: &Hunk, row: u32) -> (bool, u32) {
    let kinds: Vec<LineKind> = diff.hunk_lines(hunk).map(|line| line.kind).collect();
    let row = match row.checked_sub(1) {
        Some(n) if diff.combined => {
            let removed = kinds
                .iter()
                .skip(n as usize)
                .take_while(|&&kind| kind == LineKind::Removed)
                .count();
            row + u32::try_from(removed).unwrap_or(0)
        }
        _ => row,
    };
    row_line(&kinds, hunk.old.0, hunk.new, row)
}

/// Returns `(on_old_side, line)`. Row zero visits the first change on the new side unless it is empty.
pub(crate) fn row_line(kinds: &[LineKind], old: u32, new: (u32, u32), row: u32) -> (bool, u32) {
    // A row present only on the opposite side maps to the next line on this side.
    let side_line = |n: usize, on_old: bool| {
        let (start, theirs) = if on_old {
            (old, LineKind::Added)
        } else {
            (new.0, LineKind::Removed)
        };
        let shown = kinds
            .iter()
            .take(n)
            .filter(|&&kind| kind != theirs && kind != LineKind::NoNewline)
            .count();
        start + u32::try_from(shown).unwrap_or(u32::MAX - start)
    };
    let Some(n) = row.checked_sub(1) else {
        let first = kinds
            .iter()
            .position(|kind| matches!(kind, LineKind::Added | LineKind::Removed))
            .unwrap_or(0);
        let on_old = new.1 == 0;
        return (on_old, side_line(first, on_old));
    };
    let n = n as usize;
    let removed = kinds.get(n) == Some(&LineKind::Removed);
    (removed, side_line(n, removed))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let faces = Faces::register(reg);
    reg.extension(faces);
    ned_core::decor::namespace(reg.editor(), PENDING_NAMESPACE);
    install_options(reg)?;
    install_mode(reg)?;
    // Register span maps before any buffer opens so `keys.conflicts` sees their bindings.
    for map in [HUNK_MAP, crate::stash::STASH_SECTION_MAP, crate::extras::FILE_MAP] {
        ned_core::keymap::conflicts::declare_span_map(reg, map, GIT_MODE);
    }
    install_commands(reg)?;
    reg.background("git.visibility", sweep);
    Ok(())
}

fn install_mode(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let page = ned_core::mode::named(reg.editor(), "page")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the page mode is not defined")))?;
    let owner = reg.unit();
    let doc = "git buffers: the status, the staging buffer, diffs, logs and the process log.";
    let mut git = mode_def(GIT_MODE, page, owner, doc);
    git.lighter = Some(Arc::from("Git"));
    // Lines are truncated: a log line or a long diff line never wraps under its margin.
    if let Some(truncate) = reg
        .editor()
        .reg
        .options
        .id(ned_core::view::view::TRUNCATE_LINES.name)
    {
        git.options.push((truncate, Value::Bool(true)));
    }
    reg.mode(git)?;
    let parents = [reg.keymap("page"), reg.keymap(SECTION_MAP)];
    map::define(reg, MODE_MAP, None, Some(&parents))?;
    Ok(())
}

pub(crate) fn mode_def(name: &str, parent: ModeId, owner: UnitId, doc: &str) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(name),
        kind: ModeKind::Major,
        parent: Some(parent),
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
        doc: Arc::from(doc),
    }
}

fn install_commands(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let sync: [(&str, &str, SyncRun); 6] = [
        (
            "git.refresh",
            "In a git buffer (`git.status_dwim`): refresh it: read the repository again and show what \
             changed.",
            refresh_command,
        ),
        (
            "git.quit",
            "In a git buffer (`git.status_dwim`): quit its window, restoring the window layout it came \
             from.\n\nThe status buffer stays, to show again; a diff, revision or log buffer is killed \
             (`buffers.quit_buries_modes`). `git.quit_kill` (`\\<git-page>\\[git.quit_kill]`) kills any of them, \
             `git.quit_kill_all` (`\\[git.quit_kill_all]`) every git buffer of the repository.",
            quit_command,
        ),
        (
            "git.quit_kill",
            "In a git buffer (`git.status_dwim`): quit its window as `git.quit` does, and kill the buffer, \
             the status buffer too.",
            quit_kill,
        ),
        (
            "git.quit_kill_all",
            "In a git buffer (`git.status_dwim`): quit its window as `git.quit` does, and kill every git \
             buffer of its repository: status, diffs, logs, revisions and the process buffer.",
            quit_kill_all,
        ),
        (
            "git.section_next",
            "In a git buffer (`git.status_dwim`): move to the next visible section.",
            section_next,
        ),
        (
            "git.section_previous",
            "In a git buffer (`git.status_dwim`): move to the previous visible section.",
            section_previous,
        ),
    ];
    for (name, doc, run) in sync {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&[GIT_MODE]),
            name,
            doc,
            Handler::Sync(run),
        ))?;
    }
    for level in 1..=4u8 {
        let name = format!("git.section_level_{level}");
        let doc = format!(
            "In a git buffer (`git.status_dwim`): show every section up to level {level} and fold the \
             deeper ones."
        );
        reg.command(CommandDef::at(
            StaticPlace::Modes(&[GIT_MODE]),
            &name,
            &doc,
            Handler::Async(level_command(level)),
        ))?;
    }
    let visits: [(&str, &str, AsyncRun); 4] = [
        (
            "git.visit",
            "In a git buffer (`git.status_dwim`): visit what the section at point stands for.",
            |core, inv, _| Box::pin(visit(core, inv, Visit::Here)),
        ),
        (
            "git.visit_other",
            "In a git buffer (`git.status_dwim`): visit what the section at point stands for in another \
             window.",
            |core, inv, _| Box::pin(visit(core, inv, Visit::Other)),
        ),
        (
            "git.visit_worktree",
            "In a git buffer (`git.status_dwim`): visit the work tree's file of the section at point, at \
             the hunk's line.",
            |core, inv, _| Box::pin(visit_worktree(core, inv)),
        ),
        (
            "git.preview",
            "In a git buffer (`git.status_dwim`): show what the section at point stands for in another \
             window; this one stays selected.",
            |core, inv, _| Box::pin(visit(core, inv, Visit::Preview)),
        ),
    ];
    for (name, doc, run) in visits {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&[GIT_MODE]),
            name,
            doc,
            Handler::Async(run),
        ))?;
    }
    install_copies(reg)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Copied {
    Text(String),
    /// A revision, copied as the full hash of the commit it names.
    Rev(String),
}

enum SectionCopy {
    Region,
    /// Copies a region of a hunk's body reduced to one side, without echoing it.
    Side(String),
    Text(String),
    Rev(RepoHandle, String),
}

async fn copy_section_value(core: AsyncCx, inv: Invocation) -> CmdResult {
    let text = match core.update(|cx| section_copy(cx, &inv))?? {
        SectionCopy::Region => return kill::copy(&core, &inv).await,
        SectionCopy::Side(text) => {
            core.update(|cx| {
                kill::copy_entry(cx, KillEntry::text(text));
                select::ops::deactivate(cx.editor(), inv.view);
            })?;
            return Ok(());
        }
        SectionCopy::Text(text) => text,
        SectionCopy::Rev(repo, rev) => {
            if !revision::is_full_oid(&rev) {
                core.read(|r| crate::process_buffer::require_idle(r.editor(), inv.buffer))??;
            }
            let hash = commit_hash(&repo, &rev, false, &inv.cancel).await?;
            core.update(|cx| push_revision(cx.editor(), &repo, &hash))?;
            hash
        }
    };
    core.update(|cx| copy_echoed(cx, text))?;
    Ok(())
}

async fn copy_hash(core: AsyncCx, inv: Invocation) -> CmdResult {
    copy_commit(core, inv, false).await
}

async fn copy_short_hash(core: AsyncCx, inv: Invocation) -> CmdResult {
    copy_commit(core, inv, true).await
}

/// Only the full-hash variant of this command gives an active region precedence.
async fn copy_commit(core: AsyncCx, inv: Invocation, short: bool) -> CmdResult {
    let Some((repo, rev)) = core.update(|cx| commit_copy(cx, &inv, !short))?? else {
        return kill::copy(&core, &inv).await;
    };
    if short || !revision::is_full_oid(&rev) {
        core.read(|r| crate::process_buffer::require_idle(r.editor(), inv.buffer))??;
    }
    let hash = commit_hash(&repo, &rev, short, &inv.cancel).await?;
    core.update(|cx| {
        push_revision(cx.editor(), &repo, &hash);
        copy_echoed(cx, hash);
    })?;
    Ok(())
}

const REVISION_STACK_MAX: usize = 64;

/// `git.commit_insert_revision` consumes copied revisions newest first.
#[derive(Debug, Default)]
struct RevisionStack(VecDeque<(RepoHandle, Rc<str>)>);

fn push_revision(ed: &mut Editor, repo: &RepoHandle, rev: &str) {
    let stack = &mut ed.ext.get_or_default::<RevisionStack>().0;
    if stack.len() == REVISION_STACK_MAX {
        stack.pop_front();
    }
    stack.push_back((repo.clone(), Rc::from(rev)));
}

/// An insertion holds the only other reference until it succeeds or is cancelled.
pub(crate) fn copied_revision(ed: &Editor) -> Option<(RepoHandle, Rc<str>)> {
    let stack = &ed.ext.get::<RevisionStack>()?.0;
    stack.iter().rfind(|(_, rev)| Rc::strong_count(rev) == 1).cloned()
}

/// Another copy, even of the same hash, can arrive while Git reads the subject.
pub(crate) fn inserted_revision(ed: &mut Editor, rev: &Rc<str>) {
    if let Some(stack) = ed.ext.get_mut::<RevisionStack>() {
        stack.0.retain(|(_, copy)| !Rc::ptr_eq(copy, rev));
    }
}

/// In a unified hunk a negative prefix copies the old side and a nonnegative one the new side.
fn section_copy(cx: &mut Cx<'_>, inv: &Invocation) -> Result<SectionCopy, CmdError> {
    let (b, p) = grammar::point(cx, inv).ok_or_else(|| CmdError::user("No buffer"))?;
    let ed = cx.editor();
    if let Some(region) = region_of(ed, inv) {
        let side = match inv.prefix {
            Prefix::None => None,
            prefix => hunk_side(ed, b, region, prefix.numeric() >= 0),
        };
        return Ok(side.map_or(SectionCopy::Region, SectionCopy::Side));
    }
    let value = section_value(ed, b, p, inv.prefix.is_given())
        .ok_or_else(|| CmdError::user("No value to copy here"))?;
    match value {
        Copied::Text(text) => Ok(SectionCopy::Text(text)),
        Copied::Rev(rev) => {
            let repo = repo_of(ed, b).ok_or_else(|| CmdError::user("Not a git buffer"))?;
            Ok(SectionCopy::Rev(repo, rev))
        }
    }
}

/// Fall back to the buffer's commit anywhere in its diff. `None` means copy the region.
fn commit_copy(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    region: bool,
) -> Result<Option<(RepoHandle, String)>, CmdError> {
    let (b, p) = point_in(cx, inv)?;
    let ed = cx.editor();
    if region && region_of(ed, inv).is_some() {
        return Ok(None);
    }
    let rev = commit_at(ed, b, p)
        .or_else(|| buffer_revision(ed, b).map(|rev| rev.to_string()))
        .ok_or_else(|| CmdError::user("No commit to copy here"))?;
    let repo = repo_of(ed, b).ok_or_else(|| CmdError::user("Not a git buffer"))?;
    Ok(Some((repo, rev)))
}

fn region_of(ed: &Editor, inv: &Invocation) -> Option<Range<Pos>> {
    let sels = &ed.views.get(inv.view)?.sels;
    select::active_region(sels, sels.primary())
}

fn hunk_side(ed: &Editor, b: BufferId, region: Range<Pos>, new: bool) -> Option<String> {
    let (key, section) = section_at(ed, b, region.start)?;
    let buffer = ed.buffers.get(b)?;
    let text = buffer.text();
    let range = buffer.items.range(key)?;
    let heading = text.line_of(range.start);
    let first = text.line_of(region.start);
    if &*section.ty != "hunk" || first == heading || region.end > range.end {
        return None;
    }
    // Side by side, the region is one side's text already.
    if crate::split::hunk_split(buffer, key) {
        return None;
    }
    let start = text.line_range(first).start;
    Some(one_side(
        &text.slice(start..region.end).to_cow(),
        region.start - start,
        new,
    ))
}

fn one_side(lines: &str, skip: usize, new: bool) -> String {
    let dropped = if new { '-' } else { '+' };
    lines
        .split_inclusive('\n')
        .enumerate()
        .filter(|(_, line)| !line.starts_with(dropped))
        .map(|(i, line)| {
            if i == 0 && skip != 0 {
                &line[skip..]
            } else {
                line.strip_prefix([' ', '+', '-']).unwrap_or(line)
            }
        })
        .collect()
}

fn section_value(ed: &Editor, b: BufferId, p: Pos, prefix: bool) -> Option<Copied> {
    let (key, section) = section_at(ed, b, p)?;
    let value = section.value.as_str().unwrap_or_default();
    match &*section.ty {
        "hunk" | "process" => section_text(ed, b, key).map(Copied::Text),
        "stash" if value != "autostash" => match What::of(ed.buffers.get(b)?.items.get(key)?)? {
            What::Stash(label) => Some(Copied::Text(label.to_string())),
            _ => None,
        },
        "headers" => header_value(ed, b, p, key, prefix),
        ty @ ("file" | "stat-file") => section_path(ed, b, p, key)
            .map(|path| Copied::Text(path.to_string_lossy().into_owned()))
            .or_else(|| of_type(ty, value, prefix)),
        ty => of_type(ty, value, prefix),
    }
}

fn of_type(ty: &str, value: &str, prefix: bool) -> Option<Copied> {
    if value.is_empty() {
        return None;
    }
    Some(match ty {
        "branch" | "tag" => named(value, value, prefix),
        "commit" => Copied::Rev(value.to_owned()),
        _ => Copied::Text(value.to_owned()),
    })
}

fn section_text(ed: &Editor, b: BufferId, key: ItemKey) -> Option<String> {
    let buffer = ed.buffers.get(b)?;
    if crate::split::hunk_split(buffer, key) {
        let (source, index) = crate::split::HunkSource::of(ed, b, key)?;
        let diff = source.diff()?;
        return Some(String::from_utf8_lossy(diff.hunk_text(diff.hunks.get(index)?)).into_owned());
    }
    let range = buffer.items.range(key)?;
    Some(buffer.text().slice(range).to_cow().into_owned())
}

/// Read the path from the item because a non-UTF-8 path has an escaped section value.
pub(crate) fn section_path(ed: &Editor, b: BufferId, p: Pos, key: ItemKey) -> Option<PathBuf> {
    let item = ed.buffers.get(b)?.items.get(key)?;
    if let Some(stat) = diff_buffer::FileStat::of(item) {
        return Some(PathBuf::from(stat.path.to_os_string()));
    }
    if let Some(found) = ModelItem::of(ed, b, item) {
        if diff_buffer::compares_files(found.model.source()) {
            return None;
        }
        let (Part::File { file } | Part::Stat { file } | Part::Hunk { file, .. }) = found.part;
        return Some(PathBuf::from(found.model.file(file)?.diff().path.to_os_string()));
    }
    value_at(ed, b, p)?.file
}

pub(crate) fn file_in(top: &Path, file: &Path) -> PathBuf {
    RepoPath::from_bytes(file.as_os_str().as_encoded_bytes()).under(top)
}

pub(crate) fn commit_at(ed: &Editor, b: BufferId, p: Pos) -> Option<String> {
    let (key, section) = section_at(ed, b, p)?;
    let value = section.value.as_str().unwrap_or_default();
    let copied = match &*section.ty {
        "headers" => header_value(ed, b, p, key, false)?,
        "file" | "hunk" => return diff_buffer::plain_side(ed, b, key, false).map(|(_, rev)| rev.to_string()),
        "stash" => match data_at(ed, b, p)?.1.what {
            What::Stash(rev) => Copied::Rev(stash::shown_stash(ed, b).unwrap_or(rev).to_string()),
            _ => return None,
        },
        ty => of_type(ty, value, false)?,
    };
    match copied {
        Copied::Rev(rev) => Some(rev),
        Copied::Text(_) => None,
    }
}

/// Only the first line of the whole header card takes its value from HEAD.
fn header_value(ed: &Editor, b: BufferId, p: Pos, key: ItemKey, prefix: bool) -> Option<Copied> {
    let buffer = ed.buffers.get(b)?;
    let text = buffer.text();
    let line = text.line_of(p);
    let content = text.slice(text.line_range(line)).to_cow();
    let card = buffer.items.get(key)?.parent.unwrap_or(key);
    let header = if line == text.line_of(buffer.items.range(card)?.start) {
        None
    } else {
        Some(header_line(&content)?)
    };
    let git = ui_buffer(ed, b)?;
    match (git.view.mode(), header) {
        (status::STATUS_MODE, header) => {
            let data = buffer.ext.get::<SectionState>()?.data()?;
            status_header(data.downcast_ref::<RepoSnapshot>()?, header, prefix)
        }
        (revision::REVISION_MODE, None) => Some(Copied::Rev(revision::shown_rev(ed, b)?.rev.to_string())),
        (revision::REVISION_MODE, Some(("Parent", hash))) => Some(Copied::Rev(
            revision::shown_headers(ed, b)?.parent_oid(hash)?.to_owned(),
        )),
        (revision::REVISION_MODE, Some(("Follows" | "Precedes", tag))) => Some(tag_value(tag, prefix)),
        _ => None,
    }
}

/// `None` is the Head line. A detached HEAD has only a commit to copy, even with a prefix.
fn status_header(snapshot: &RepoSnapshot, header: Option<(&str, &str)>, prefix: bool) -> Option<Copied> {
    let refs = &snapshot.refs;
    let (name, rev) = match header {
        None => {
            let head = refs.head.as_ref()?;
            let Some(branch) = &snapshot.head.branch else {
                return Some(Copied::Rev(head.oid.clone()));
            };
            (branch, &head.oid)
        }
        Some(("Merge" | "Rebase", _)) => refs.upstream.as_ref().map(|r| (&r.name, &r.oid))?,
        Some(("Push", _)) => refs.push.as_ref().map(|r| (&r.name, &r.oid))?,
        Some(("Tag" | "Tags", _)) => {
            let this = refs.tag.as_ref().map(|t| &t.tag);
            let tag = this.or(refs.next_tag.as_ref().map(|t| &t.tag))?;
            return Some(tag_value(tag, prefix));
        }
        Some(_) => return None,
    };
    Some(named(name, rev, prefix))
}

fn tag_value(tag: &str, prefix: bool) -> Copied {
    named(tag, &format!("refs/tags/{tag}"), prefix)
}

fn header_line(line: &str) -> Option<(&str, &str)> {
    let (label, rest) = line.split_once(':')?;
    Some((label, rest.split_whitespace().next().unwrap_or_default()))
}

fn named(name: &str, rev: &str, prefix: bool) -> Copied {
    if prefix {
        Copied::Text(name.to_owned())
    } else {
        Copied::Rev(rev.to_owned())
    }
}

fn buffer_revision(ed: &Editor, b: BufferId) -> Option<Arc<str>> {
    match ui_buffer(ed, b)?.view.mode() {
        status::STATUS_MODE => Some(Arc::from("HEAD")),
        revision::REVISION_MODE => revision::shown_rev(ed, b).map(|rev| rev.rev),
        diff_buffer::DIFF_MODE => diff_buffer::shown_revision(ed, b),
        stash::STASH_MODE => stash::shown_stash(ed, b),
        _ => None,
    }
}

/// Let Git abbreviate as in the log. Ambiguous prefixes can exceed `core.abbrev`.
pub(crate) async fn commit_hash(
    repo: &RepoHandle,
    rev: &str,
    short: bool,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    if !short && revision::is_full_oid(rev) {
        return Ok(rev.to_owned());
    }
    // An annotated tag has its own object id. Copy the commit's id instead.
    let peeled = format!("{rev}^{{commit}}");
    let mut args = vec!["rev-parse", "--verify", "--quiet"];
    if short {
        args.push("--short");
    }
    args.push(&peeled);
    let out = repo
        .run(GitInvocation::read(args), cancel.clone())
        .await
        .map_err(git_error)?;
    if !out.success() {
        return Err(CmdError::user(format!("{rev} is not a commit")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
}

/// Echo only the first line so a whole hunk doesn't fill `Messages`.
pub(crate) fn copy_echoed(cx: &mut Cx<'_>, text: String) {
    let echo = Arc::<str>::from(text.lines().next().unwrap_or_default());
    kill_new(cx, KillEntry::text(text));
    cx.editor().message(echo);
}

fn install_copies(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, &str, AsyncRun); 3] = [
        (
            "git.copy_section_value",
            "In a git buffer (`git.status_dwim`): copy the value of the section at point: a commit's full \
             hash, a file's path, a hunk's text.\n\nA branch's or tag's full hash, its name with a prefix; a \
             stash's name; on the status buffer's `Head:`, `Merge:`, `Push:` and `Tag:` lines the full hash \
             of `HEAD`, the upstream, the push target and the tag (their names with a prefix); on a revision \
             buffer's first line the revision's, on a `Parent:` line the parent's, on its `Follows:` and \
             `Precedes:` lines the tag's (its name with a prefix). A hunk's text is echoed by its heading. \
             The value goes to the kill ring and the clipboard and is echoed. With an active region, copy \
             the region; with a prefix and a region inside a hunk's body, its lines of the new side without \
             the `+`/`-` column (of the old side for a negative prefix).",
            |core, inv, _| Box::pin(copy_section_value(core, inv)),
        ),
        (
            "git.copy_hash",
            "In a git buffer (`git.status_dwim`): copy the full hash of the commit at point, else of the \
             buffer's commit, so in a commit's diff point can be anywhere.\n\n\
             The commit at point: a commit's line in a log, the status or the refs, a branch's, a tag's, a \
             stash's, the status buffer's `Head:`, `Merge:`, `Push:` and `Tag:` lines, a revision buffer's \
             first line and its `Parent:` lines. Elsewhere the buffer's: a revision or stash buffer's \
             commit, also on its hunks and its message; `B` of a diff of `A..B` or `A...B`; the revision a \
             diff against the work tree starts from; `HEAD` in the status buffer. The hash goes to the kill \
             ring and the clipboard and is echoed. With an active region, copy the region. \
             `git.copy_short_hash` copies the short hash.",
            |core, inv, _| Box::pin(copy_hash(core, inv)),
        ),
        (
            "git.copy_short_hash",
            "In a git buffer (`git.status_dwim`): copy the short hash of the commit at point, else of the \
             buffer's commit, as the log shows it.\n\nThe commit `git.copy_hash` copies, with point anywhere \
             in a commit's diff. The short hash is git's (`git rev-parse --short`): `core.abbrev`'s length, \
             longer where that would name more than one object. It goes to the kill ring and the clipboard \
             and is echoed.",
            |core, inv, _| Box::pin(copy_short_hash(core, inv)),
        ),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&[GIT_MODE]),
            name,
            doc,
            Handler::Async(run),
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;

    use super::*;

    #[test]
    fn status_installs_file_rows_while_the_header_and_recent_commits_catch_up() {
        let shows = Scopes::STATUS_BUFFER;
        let mut last = RepoSnapshot::default();
        last.answered = shows;
        Arc::make_mut(&mut last.refs).head = Some(ned_git::repo::snapshot::HeaderRef {
            oid: "old".into(),
            ..Default::default()
        });
        Arc::make_mut(&mut last.logs).recent.entries = Arc::new(vec![ned_git::parse::log::LogEntry {
            oid: "old".into(),
            ..Default::default()
        }]);
        last.staged = Arc::new(ned_git::parse::diff::parse(&Bytes::from_static(
            b"diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n+new\n",
        )));
        assert!(!last.staged.is_empty());
        let mut next = last.clone();
        next.staged = Arc::default();
        next.writes += 1;
        next.pending = Scopes::LOCAL_COMMITS;
        Arc::make_mut(&mut next.refs).head.as_mut().unwrap().oid = "new".into();
        let displayed = |next: &RepoSnapshot, previous: &RepoSnapshot, tip: &str| {
            for returning in [false, true] {
                assert!(!keep_previous(Some(previous), next, shows, returning));
            }
            let mut shown = Arc::new(next.clone());
            pair_tip(&mut shown, Some(previous));
            assert!(shown.staged.is_empty());
            assert_eq!(shown.writes, next.writes);
            assert_eq!(shown.failed, next.failed);
            assert_eq!(shown.refs.head.as_ref().unwrap().oid, tip);
            assert_eq!(shown.logs.recent.entries[0].oid, tip);
            shown
        };
        let pending = displayed(&next, &last, "old");
        next.pending = Scopes::empty();
        next.failed = Scopes::LOCAL_COMMITS;
        let failed = displayed(&next, &pending, "old");
        next.failed = Scopes::empty();
        let logs = Arc::make_mut(&mut next.logs);
        Arc::make_mut(&mut logs.recent.entries)[0].oid = "new".into();
        displayed(&next, &failed, "new");
        next.pending = Scopes::HEADER_REFS;
        next.refs = last.refs.clone();
        displayed(&next, &last, "old");
    }

    #[test]
    fn a_first_listing_prepared_while_hidden_keeps_taking_live_rows() {
        let shows = Scopes::STATUS_BUFFER;
        let mut last = RepoSnapshot::default();
        last.answered = Scopes::HEAD | Scopes::UNSTAGED;
        let mut next = last.clone();
        next.untracked_ready = true;
        next.pending = Scopes::STAGED;
        assert!(!keep_previous(Some(&last), &next, shows, true));
        last.answered = shows;
        assert!(keep_previous(Some(&last), &next, shows, true));
    }

    #[test]
    fn a_moved_worktree_keeps_partial_rows_until_the_new_handle_catches_up() {
        let shows = Scopes::STATUS_BUFFER;
        let mut next = RepoSnapshot::default();
        next.answered = Scopes::HEAD;
        next.stale = shows - Scopes::HEAD;
        let mut last = next.clone();
        last.untracked_ready = true;
        assert!(keep_previous(Some(&last), &next, shows, true));
        next.untracked_ready = true;
        assert!(!keep_previous(Some(&last), &next, shows, true));
        last.answered |= Scopes::UNSTAGED;
        assert!(keep_previous(Some(&last), &next, shows, true));
    }

    #[test]
    fn a_backslash_in_a_hosts_name_names_no_other_file() {
        use ned_platform::fs::ssh::RemoteName;
        let file = file_in(Path::new("/ssh:h:/w"), Path::new("notes\\plan"));
        let name = RemoteName::parse(&file).expect("a remote name");
        assert_ne!(name.path(), Path::new("/w/notes/plan"));
        let operand = RemoteName::operand(&file);
        assert_eq!(operand.is_err(), ned_platform::RUNNING_ON_WINDOWS, "{operand:?}");
    }

    #[test]
    fn paths_that_are_not_utf8_keep_identities_of_their_own() {
        assert_eq!(path_identity(&RepoPath::from("dir/a.txt")), "dir/a.txt");
        let (a, b) = (RepoPath::from_bytes(b"a\xff"), RepoPath::from_bytes(b"a\xfe"));
        assert_eq!(a.to_str_lossy(), b.to_str_lossy(), "the same name on screen");
        assert_ne!(path_identity(&a), path_identity(&b));
        assert!(path_identity(&a).starts_with('\0'));
    }

    #[test]
    fn a_hunk_line_leads_to_its_side_and_the_heading_to_the_first_change() {
        let raw = Bytes::from_static(
            b"diff --git a/b.py b/b.py\n--- a/b.py\n+++ b/b.py\n@@ -1,3 +1,4 @@\n def f():\n-    x\n+    y\n+    z\n \n",
        );
        let diff = ned_git::parse::diff::parse(&raw);
        let file = diff.files.first().expect("a file");
        let hunk = file.hunks.first().expect("a hunk");
        assert_eq!(
            hunk_line(file, hunk, 0),
            (false, 2),
            "the `@@` line: the first change"
        );
        assert_eq!(
            hunk_line(file, hunk, 1),
            (false, 1),
            "a context line: the new side"
        );
        assert_eq!(
            hunk_line(file, hunk, 2),
            (true, 2),
            "a removed line: the old side"
        );
        assert_eq!(hunk_line(file, hunk, 4), (false, 3), "the second added line");
        assert_eq!(hunk_line(file, hunk, 5), (false, 4), "the context after them");
        let raw = Bytes::from_static(
            b"diff --git a/c.py b/c.py\ndeleted file mode 100644\n--- a/c.py\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-x\n-y\n",
        );
        let diff = ned_git::parse::diff::parse(&raw);
        let file = diff.files.first().expect("a file");
        let hunk = file.hunks.first().expect("a hunk");
        assert_eq!(
            hunk_line(file, hunk, 0),
            (true, 1),
            "a deleted file's `@@` line: its first line"
        );
    }
}
