// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Diff buffers (`diff: REPO`) open in another window, with one unlocked buffer per repository.
//! Staged and unstaged diffs use the snapshot unless Git needs extra arguments.
//! Stream the first query as it arrives. Keep the displayed diff until a refresh succeeds.

use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BufferId, CancelToken, Generation, ItemKey, KeymapId, Pos, Prio};
use ned_complete::pickers::symbols::{SymbolsSource, define_symbols_source};
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink};
use ned_core::command::{Args, StaticPlace};
use ned_core::keymap::map::{Predicate, define_predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::list::index::{FileRef, Item, ItemKind, LocPos, Target, Visit};
use ned_core::list::target;
use ned_core::menu::spec::split_files;
use ned_core::mode::ModeDef;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::visibility;
use ned_core::section::{IdentityTable, Node, SectionSpec, SectionState, SectionWriter, section_at};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, TaskScope};
use ned_git::cli::{Input, Invocation as GitInvocation};
use ned_git::diff_model::{DiffModel, DiffModels, DiffSource, ModelFile, Progress, stat_of};
use ned_git::parse::diff::{DiffSet, FileDiff, FileStatus, LineKind};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::{RepoHandle, RepoSnapshot, Scopes};
use ned_text::{Decoration, Selection};
use parking_lot::Mutex;
use tokio::sync::watch;

use crate::AsyncRun;
use crate::SyncRun;
use crate::commit;
use crate::diff_look::{self, DiffText, LookToggles};
use crate::revision::{self, BlobRead, FileVersion, Purpose, VisitOrder};
use crate::sections::{
    self, Change, DiffItem, Faces, GIT_MODE, GitView, HunkPart, Readiness, What, mode_def,
};
use crate::status::{self, Sections};
use crate::suffixes;

pub const DIFF_MODE: &str = "git-diff";

pub const DIFF_MENU: &str = "git.diff";

pub const DIFF_REFRESH_MENU: &str = "git.diff_refresh";

const RENDER_EVERY: Duration = Duration::from_millis(80);

pub fn models(cx: &mut Cx<'_>) -> Arc<DiffModels> {
    if let Some(models) = cx.editor().ext.get::<Arc<DiffModels>>() {
        return Arc::clone(models);
    }
    let models = Arc::new(DiffModels::new(cx.services().rt.clone()));
    cx.editor().ext.insert(Arc::clone(&models));
    models
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    Stat { file: usize },
    File { file: usize },
    Hunk { file: usize, part: HunkPart },
}

/// Items can survive a render. Resolve their indices against the displayed document's model.
#[derive(Clone, Debug)]
pub struct ModelItem {
    pub model: Arc<DiffModel>,
    pub part: Part,
}

impl ModelItem {
    pub fn item(part: Part) -> Item {
        DiffItem::item(part, false)
    }

    pub fn stamp(item: &Item) -> Option<u64> {
        DiffItem::<Part>::stamp(item)
    }

    pub fn of(ed: &Editor, b: BufferId, item: &Item) -> Option<ModelItem> {
        if let Some(&part) = Part::of(item) {
            return Some(ModelItem {
                model: shown_model(ed, b)
                    .or_else(|| crate::stash::Group::of(ed, b, item).map(|g| Arc::clone(&g.model)))?,
                part,
            });
        }
        // Live queries also serve model readers such as the diff editor and git.apply.
        let state = ed.buffers.get(b)?.ext.get::<SectionState>()?;
        let live = state.data()?.downcast_ref::<DiffDocument>()?;
        let part = match *What::of(item)? {
            What::File { file, .. } => {
                // A stat and its heading select the same change but have different visits.
                let parent = item.parent.and_then(|key| state.table().get(state.node_of(key)?));
                if parent.is_some_and(|node| &*node.ty == "diffstat") {
                    Part::Stat { file }
                } else {
                    Part::File { file }
                }
            }
            What::Hunk { file, part, .. } => Part::Hunk { file, part },
            _ => return None,
        };
        Some(ModelItem {
            model: Arc::clone(&live.model),
            part,
        })
    }
}

/// Log patches have no model, so file sections carry their own paths.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileStat {
    /// Repository-relative name, including paths Git quotes for display.
    pub path: RepoPath,
    orig: Option<RepoPath>,
}

impl FileStat {
    fn item(self) -> Item {
        Item::new(ItemKind::Section { depth: 0 }).with_payload(Arc::new(self))
    }

    fn stamp(&self) -> u64 {
        let mut h = rustc_hash::FxHasher::default();
        self.hash(&mut h);
        h.finish()
    }

    pub(crate) fn of(item: &Item) -> Option<&FileStat> {
        item.payload.as_deref()?.downcast_ref::<FileStat>()
    }
}

/// Log hunks carry the patch needed to apply them.
pub(crate) struct PatchHunk {
    pub diff: Arc<DiffSet>,
    pub file: usize,
    pub hunk: usize,
}

impl PatchHunk {
    /// Only the file header and selected hunk affect the patch this item can apply.
    fn item(diff: &Arc<DiffSet>, file: usize, hunk: usize) -> (Item, u64) {
        let mut h = rustc_hash::FxHasher::default();
        let of = &diff.files[file];
        of.header_lines().for_each(|line| line.hash(&mut h));
        of.hunk_text(&of.hunks[hunk]).hash(&mut h);
        let payload = PatchHunk {
            diff: Arc::clone(diff),
            file,
            hunk,
        };
        (
            Item::new(ItemKind::Section { depth: 0 }).with_payload(Arc::new(payload)),
            h.finish(),
        )
    }

    pub(crate) fn of(item: &Item) -> Option<&PatchHunk> {
        item.payload.as_deref()?.downcast_ref::<PatchHunk>()
    }
}

impl Part {
    pub fn of(item: &Item) -> Option<&Part> {
        Some(&DiffItem::<Part>::of(item)?.value)
    }

    pub(crate) fn text_hunk(self) -> Option<(usize, usize)> {
        match self {
            Part::Hunk {
                file,
                part: HunkPart::Hunk(hunk),
            } => Some((file, hunk)),
            _ => None,
        }
    }
}

pub(crate) fn shown_model(ed: &Editor, b: BufferId) -> Option<Arc<DiffModel>> {
    let data = ed.buffers.get(b)?.ext.get::<SectionState>()?.data()?;
    if let Some(doc) = data.downcast_ref::<revision::Revision>() {
        return Some(Arc::clone(&doc.model));
    }
    Some(Arc::clone(&data.downcast_ref::<DiffDocument>()?.model))
}

/// Keep the displayed file indices and arguments together, even while a new query is loading.
pub(crate) struct DiffDocument {
    pub snapshot: Arc<RepoSnapshot>,
    model: Arc<DiffModel>,
    query: Query,
}

pub(crate) fn live_query(ed: &Editor, b: BufferId) -> Option<Query> {
    let data = ed.buffers.get(b)?.ext.get::<SectionState>()?.data()?;
    let query = &data.downcast_ref::<DiffDocument>()?.query;
    query.live.map(|_| query.clone())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffSpec {
    Unstaged,
    Staged,
    Query(Query),
}

impl DiffSpec {
    fn scope(&self) -> Scopes {
        match self {
            Self::Unstaged => Scopes::UNSTAGED,
            Self::Staged => Scopes::STAGED,
            Self::Query(_) => Scopes::empty(),
        }
    }

    pub fn with_args(&self, args: &DiffArgs) -> DiffSpec {
        if args.0.iter().all(|a| &**a == STAT) {
            return self.clone();
        }
        DiffSpec::Query(args.apply(self.query()))
    }

    fn query(&self) -> Query {
        match self {
            DiffSpec::Unstaged => Query {
                live: Some(Change::Unstaged),
                ..Query::new(
                    &["diff", "--ita-visible-in-index", "--"],
                    "Unstaged changes",
                    true,
                    ("{index}", "{worktree}"),
                )
            },
            DiffSpec::Staged => Query {
                live: Some(Change::Staged),
                depends: Scopes::STAGED | Scopes::HEAD,
                ..Query::new(
                    &[
                        "diff",
                        "--ita-invisible-in-index",
                        "--cached",
                        "--ignore-submodules=dirty",
                        "--",
                    ],
                    "Staged changes",
                    false,
                    ("HEAD", "{index}"),
                )
            },
            DiffSpec::Query(query) => query.clone(),
        }
    }
}

/// Ned renders `--stat` from the diff itself.
const STAT: &str = "--stat";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffArgs(Vec<Arc<str>>);

impl DiffArgs {
    pub fn new(args: Vec<Arc<str>>) -> DiffArgs {
        DiffArgs(args)
    }

    pub fn git_default() -> DiffArgs {
        DiffArgs(vec![Arc::from(STAT)])
    }

    pub fn menu(&self) -> &[Arc<str>] {
        &self.0
    }

    pub fn stat(&self) -> bool {
        split_files(&self.0).0.iter().any(|a| &**a == STAT)
    }

    pub(crate) fn apply(&self, mut query: Query) -> Query {
        let (flags, files) = split_files(&self.0);
        if !files.is_empty() && !query.no_index() {
            query = query.with_files(&crate::menus::file_operands(files).collect::<Vec<_>>());
        }
        let flags: Vec<_> = flags.iter().map(AsRef::as_ref).filter(|a| *a != STAT).collect();
        query.with_flags(&flags)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub args: Arc<[OsString]>,
    /// Start here on refresh so new menu flags replace the old ones.
    /// The arguments without the menu's.
    base: Arc<[OsString]>,
    live: Option<Change>,
    pub title: Arc<str>,
    /// The new side is the work tree.
    pub worktree: bool,
    /// Old and new revision names, including placeholders such as `{index}`.
    pub revs: (Arc<str>, Arc<str>),
    pub depends: Scopes,
}

impl Query {
    pub fn new(args: &[&str], title: &str, worktree: bool, revs: (&str, &str)) -> Query {
        let args: Arc<[OsString]> = args.iter().map(OsString::from).collect();
        Query {
            base: Arc::clone(&args),
            live: None,
            args,
            title: Arc::from(title),
            worktree,
            revs: (Arc::from(revs.0), Arc::from(revs.1)),
            depends: if worktree {
                let changes = Scopes::UNSTAGED | Scopes::STAGED | Scopes::HEAD;
                if matches!(revs.0, "HEAD" | revision::INDEX) || revision::is_full_oid(revs.0) {
                    changes
                } else {
                    changes | Scopes::REFS
                }
            } else {
                Scopes::HEAD | Scopes::REFS
            },
        }
    }

    pub fn with_flags(&self, flags: &[&str]) -> Query {
        let at = self
            .base
            .iter()
            .position(|a| a == "--")
            .unwrap_or(self.base.len());
        let args = self.base[..at]
            .iter()
            .cloned()
            .chain(flags.iter().map(OsString::from))
            .chain(self.base[at..].iter().cloned())
            .collect();
        Query { args, ..self.clone() }
    }

    pub(crate) fn range(&self) -> Option<&str> {
        match &*self.base {
            [diff, range, ..] if diff == "diff" => range.to_str().filter(|r| r.contains("..")),
            _ => None,
        }
    }

    pub(crate) fn is_commit(&self) -> bool {
        self.base.first().is_some_and(|arg| arg == "show")
    }

    /// The old side's label can name a merge base. History and line mapping need its commit.
    pub(crate) async fn old_rev(
        &self,
        core: &AsyncCx,
        repo: &RepoHandle,
        quit: &CancelToken,
    ) -> Result<String, CmdError> {
        let Some((from, to, true)) = self.range().and_then(range_ends) else {
            return Ok(self.revs.0.to_string());
        };
        let _search = core.keep_interruptible(quit);
        let base =
            crate::menus::read_git_bytes_with_cancel(repo, &["merge-base", from, to], quit.clone()).await?;
        Ok(String::from_utf8_lossy(base.trim_ascii()).into_owned())
    }

    pub(crate) fn files(&self) -> &[OsString] {
        file_args(&self.base)
    }

    pub(crate) fn no_index(&self) -> bool {
        ned_git::ops::DiffQuery::no_index(&self.base)
    }

    fn heading(&self) -> Arc<str> {
        if let Some(path) = self.files().first()
            && !self.no_index()
        {
            let file = RepoPath::from_bytes(path.as_encoded_bytes());
            return format!("{} in file {}", self.title, file.heading()).into();
        }
        Arc::clone(&self.title)
    }

    pub(crate) fn with_files(&self, files: &[OsString]) -> Query {
        let at = self
            .base
            .iter()
            .position(|a| a == "--")
            .unwrap_or(self.base.len());
        let base: Arc<[OsString]> = self.base[..at]
            .iter()
            .cloned()
            .chain(std::iter::once(OsString::from("--")))
            .chain(files.iter().cloned())
            .collect();
        Query {
            args: Arc::clone(&base),
            base,
            ..self.clone()
        }
    }
}

fn file_args(args: &[OsString]) -> &[OsString] {
    let at = args.iter().position(|a| a == "--");
    at.map_or(&[], |at| &args[at + 1..])
}

fn switched_range(range: &str) -> String {
    match range.split_once("...") {
        Some((from, to)) => format!("{from}..{to}"),
        None => range.replacen("..", "...", 1),
    }
}

fn flipped_range(range: &str) -> String {
    let dots = if range.contains("...") { "..." } else { ".." };
    match range.split_once(dots) {
        Some((from, to)) => format!("{to}{dots}{from}"),
        None => range.to_owned(),
    }
}

pub(crate) fn generation_of(snapshot: &RepoSnapshot, scopes: Scopes) -> Generation {
    scopes
        .iter()
        .map(|scope| snapshot.refreshed(scope))
        .max()
        .unwrap_or_default()
}

#[derive(Default)]
struct Current {
    shown: Option<Arc<DiffModel>>,
    loading: Option<Arc<DiffModel>>,
}

impl Current {
    fn for_render(&self) -> Option<Arc<DiffModel>> {
        self.loading
            .as_ref()
            .filter(|model| model.progress().succeeded)
            .or(self.shown.as_ref())
            .or(self.loading.as_ref())
            .cloned()
    }
}

pub(crate) struct Loaded {
    models: Arc<DiffModels>,
    current: Mutex<Current>,
    /// A new read must wake the follower even if the previous Git process is silent.
    ticks: watch::Sender<u64>,
}

impl Loaded {
    pub(crate) fn new(models: Arc<DiffModels>) -> Arc<Loaded> {
        Arc::new(Loaded {
            models,
            current: Mutex::default(),
            ticks: watch::Sender::new(0),
        })
    }

    /// A refresh can reuse a complete result for the same arguments. For a
    /// different query the section document owns the old model until the swap.
    pub(crate) fn model(&self, repo: &RepoHandle, snapshot: &RepoSnapshot, query: &Query) -> Arc<DiffModel> {
        let mut current = self.current.lock();
        let newest = current.loading.as_ref().or(current.shown.as_ref());
        // Even a fixed commit needs a new generation to retry a failed query.
        let depends = if query.depends.is_empty() {
            Scopes::HEAD | Scopes::REFS
        } else {
            query.depends
        };
        let generation = generation_of(snapshot, depends);
        let same =
            newest.is_some_and(|m| m.worktree() == repo.paths().worktree && args_of(m) == Some(&query.args));
        if !same || newest.is_some_and(|m| m.needs_refresh(generation, !query.depends.is_empty())) {
            let model = self
                .models
                .query(repo, generation, Arc::clone(&query.args), query.worktree);
            if !same {
                current.shown = None;
            }
            current.loading = Some(model);
            self.ticks.send_modify(|t| *t += 1);
        }
        // One of the two is set: a model was made above when neither was.
        current.for_render().unwrap_or_else(|| {
            self.models
                .query(repo, generation, Arc::clone(&query.args), query.worktree)
        })
    }

    pub(crate) fn for_render(&self) -> Option<Arc<DiffModel>> {
        self.current.lock().for_render()
    }

    pub(crate) fn error(&self) -> Option<Arc<str>> {
        let current = self.current.lock();
        let newest = current.loading.as_ref().or(current.shown.as_ref())?;
        newest.progress().done.then(|| newest.error()).flatten()
    }

    /// A completed build can still lose a race with a new request. Only the
    /// model that reached the section table may stand in for a later refresh.
    pub(crate) fn installed(&self, ed: &Editor, b: BufferId) {
        let Some(installed) = shown_model(ed, b) else {
            self.restore(None);
            return;
        };
        let mut current = self.current.lock();
        if installed.progress().succeeded
            && current
                .loading
                .as_ref()
                .is_some_and(|m| Arc::ptr_eq(m, &installed))
        {
            // Git may have finished during preparation. Leave its final
            // notification available to the follower even after a partial swap.
            current.shown = Some(installed);
        }
    }

    /// Resume a cancelled visit's predecessor. A snapshot has no query.
    pub(crate) fn restore(&self, installed: Option<Arc<DiffModel>>) {
        let mut current = self.current.lock();
        if installed.is_none() && current.loading.is_none() && current.shown.is_none() {
            return;
        }
        *current = Current::default();
        if let Some(model) = installed {
            if model.progress().succeeded {
                current.shown = Some(model);
            } else {
                current.loading = Some(model);
            }
        }
        self.ticks.send_modify(|t| *t += 1);
    }

    pub(crate) fn retry_cancelled(&self) {
        let mut current = self.current.lock();
        if current.loading.as_ref().is_some_and(|m| m.progress().cancelled) {
            current.loading = None;
        }
    }
}

impl Reads for Loaded {
    type Read = DiffModel;

    fn ticks(&self) -> watch::Receiver<u64> {
        self.ticks.subscribe()
    }

    fn loading(&self) -> Option<(Arc<DiffModel>, bool)> {
        let current = self.current.lock();
        let loading = current.loading.clone()?;
        Some((loading, current.shown.is_some()))
    }
}

impl Read for DiffModel {
    type Tick = Progress;

    fn changes(&self) -> watch::Receiver<Progress> {
        self.subscribe()
    }

    fn complete(&self) -> bool {
        self.progress().done
    }
}

/// A stopped stream can still have useful rows. Without any, wait for the
/// other groups before deciding whether the replacement was abandoned.
pub(crate) fn patch_readiness(streams: impl IntoIterator<Item = Progress>) -> Readiness {
    let mut waiting = false;
    let mut cancelled = false;
    let mut has_files = false;
    for progress in streams {
        has_files |= progress.files > 0;
        waiting |= !progress.done;
        cancelled |= progress.cancelled;
    }
    if has_files && waiting {
        Readiness::Streaming
    } else if has_files {
        Readiness::Ready
    } else if waiting {
        Readiness::Waiting
    } else if cancelled {
        Readiness::Cancelled
    } else {
        // Successful empty patches and terminal diagnostics can both be drawn.
        Readiness::Ready
    }
}

fn args_of(model: &DiffModel) -> Option<&Arc<[OsString]>> {
    match model.source() {
        DiffSource::Query { args, .. } => Some(args),
        DiffSource::Unstaged | DiffSource::Staged => None,
    }
}

pub(crate) trait Read: Send + Sync + 'static {
    type Tick: Send + Sync + 'static;
    /// Its progress: it changes with each batch and at the end.
    fn changes(&self) -> watch::Receiver<Self::Tick>;
    fn complete(&self) -> bool;
}

pub(crate) trait Reads: Send + Sync + 'static {
    type Read: Read;
    /// Ticks when a newer read starts.
    fn ticks(&self) -> watch::Receiver<u64>;
    /// The read to follow, and whether it replaces one on screen (which stays until it is complete).
    fn loading(&self) -> Option<(Arc<Self::Read>, bool)>;
}

enum Followed {
    Complete,
    Newer,
    Gone,
}

/// A strong reference would keep the buffer's progress channel open.
/// Drop superseded reads promptly so their Git processes stop.
pub(crate) fn follow<S: Reads>(cx: &mut Cx<'_>, b: BufferId, reads: &Arc<S>, name: &str) {
    let mut ticks = reads.ticks();
    let reads = Arc::downgrade(reads);
    cx.spawn(TaskScope::Detached, name, move |core| {
        Box::pin(async move {
            loop {
                let loading = reads.upgrade().and_then(|reads| reads.loading());
                let followed = match loading {
                    Some((read, replacing)) => follow_read(&core, b, read, replacing, &mut ticks).await,
                    None => Followed::Complete,
                };
                match followed {
                    Followed::Gone => return,
                    Followed::Newer => {}
                    Followed::Complete => {
                        if ticks.changed().await.is_err() || !alive(&core, b) {
                            return;
                        }
                    }
                }
            }
        })
    });
}

async fn follow_read<R: Read>(
    core: &AsyncCx,
    b: BufferId,
    read: Arc<R>,
    replacing: bool,
    ticks: &mut watch::Receiver<u64>,
) -> Followed {
    let clock = Arc::clone(&core.services().clock);
    let mut progress = read.changes();
    let mut renders = 0;
    loop {
        progress.borrow_and_update();
        let complete = read.complete();
        if !alive(core, b) {
            return Followed::Gone;
        }
        if complete || !replacing {
            let _ = core.update(|cx| sections::request_render(cx.editor(), b));
            renders += 1;
        }
        if complete {
            return Followed::Complete;
        }
        // Throttle only this read's later batches. A replacement needs its first frame at once.
        let batch = async {
            if renders > 2 {
                clock.sleep(RENDER_EVERY).await;
            }
            progress.changed().await
        };
        tokio::select! {
            biased;
            newer = ticks.changed() => return if newer.is_ok() { Followed::Newer } else { Followed::Gone },
            next = batch => if next.is_err() { return Followed::Complete },
        }
    }
}

fn alive(core: &AsyncCx, b: BufferId) -> bool {
    core.read(|r| sections::ui_buffer(r.editor(), b).is_some())
        .unwrap_or(false)
}

pub(crate) struct DiffBuffer {
    state: Arc<DiffState>,
}

#[derive(Clone, PartialEq, Eq)]
struct DiffRequest {
    spec: DiffSpec,
    args: DiffArgs,
    /// Keep the previous file filter so toggling it again restores it.
    suspended: Vec<OsString>,
}

impl DiffRequest {
    fn new(spec: DiffSpec, args: DiffArgs) -> Self {
        Self {
            spec,
            args,
            suspended: Vec::new(),
        }
    }

    fn effective(&self) -> DiffSpec {
        self.spec.with_args(&self.args)
    }
}

struct DiffState {
    shown: Mutex<DiffRequest>,
    pending: Mutex<Option<DiffRequest>>,
    loaded: Arc<Loaded>,
}

impl DiffState {
    fn requested(&self) -> DiffRequest {
        self.pending
            .lock()
            .clone()
            .unwrap_or_else(|| self.shown.lock().clone())
    }

    /// Opening another diff and changing this one's filter both replace the
    /// document. Commit its options and suspended filter only with its rows.
    fn request(&self, repo: &RepoHandle, next: DiffRequest) -> bool {
        let spec = next.effective();
        let changed = *self.shown.lock() != next;
        let replaced = std::mem::replace(&mut *self.pending.lock(), changed.then_some(next));
        let snapshot = repo.snapshot();
        match spec {
            DiffSpec::Query(query) => {
                self.loaded.retry_cancelled();
                self.loaded.model(repo, &snapshot, &query);
            }
            spec => {
                self.loaded.restore(None);
                // A first visit has no window subscription to start a stale read.
                let scope = spec.scope();
                if !snapshot.rows_ready(scope) && !snapshot.pending.contains(scope) {
                    repo.refresh(scope);
                }
            }
        }
        changed || replaced.is_some()
    }
}

struct DiffView {
    sections: Sections,
    state: Arc<DiffState>,
}

impl GitView for DiffView {
    fn mode(&self) -> &str {
        DIFF_MODE
    }

    fn side_by_side(&self) -> Option<bool> {
        Some(self.sections.style().side_by_side)
    }

    fn with_layout(&self, on: bool) -> Option<Arc<dyn GitView>> {
        Some(Arc::new(Self {
            sections: self.sections.with_layout(on),
            state: self.state.clone(),
        }))
    }

    /// Keep all dependencies fresh because the same buffer can switch diffs.
    fn scopes(&self) -> Scopes {
        Scopes::STATUS | Scopes::UNSTAGED | Scopes::STAGED | Scopes::HEAD | Scopes::REFS
    }

    fn retry_queries(&self, _cx: &mut Cx<'_>, _b: BufferId, _repo: &RepoHandle) {
        self.state.loaded.retry_cancelled();
    }

    fn awaiting_replacement(&self) -> bool {
        self.state.pending.lock().is_some()
    }

    fn cancel_open(&self, ed: &mut Editor, b: BufferId) {
        self.state.pending.lock().take();
        self.state.loaded.restore(shown_model(ed, b));
    }

    fn rendered(&self, cx: &mut Cx<'_>, b: BufferId) {
        if let Some(request) = self.state.pending.lock().take() {
            ned_core::menu::engine::discard_drafts(cx.editor(), b);
            *self.state.shown.lock() = request;
        }
        self.state.loaded.installed(cx.editor(), b);
        crate::extras::BufferLock::refresh(cx.editor(), b, None);
    }

    fn query_error(&self) -> Option<Arc<str>> {
        match self.state.requested().effective() {
            DiffSpec::Query(_) => self.state.loaded.error(),
            _ => None,
        }
    }

    fn readiness(&self, repo: &RepoHandle, snapshot: &RepoSnapshot) -> Readiness {
        match self.state.requested().effective() {
            DiffSpec::Query(query) => {
                let model = self.state.loaded.model(repo, snapshot, &query);
                patch_readiness([model.progress()])
            }
            spec => Readiness::Snapshot(spec.scope()),
        }
    }

    fn build(
        &self,
        repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        let request = self.state.requested();
        let spec = request.effective();
        let s = &self.sections;
        s.error(w, snapshot);
        let stat = request.args.stat();
        match spec {
            DiffSpec::Unstaged => {
                snapshot_diff(w, s, snapshot, Change::Unstaged, "Unstaged changes", stat, true)
            }
            DiffSpec::Staged => snapshot_diff(w, s, snapshot, Change::Staged, "Staged changes", stat, true),
            DiffSpec::Query(query) => {
                let model = self.state.loaded.model(repo, snapshot, &query);
                let snapshot = if let Some(change) = query.live {
                    // Check before copying files so the last batch can't make a partial total look final.
                    let complete = model.progress().succeeded;
                    let mut shown = snapshot.as_ref().clone();
                    let diff = Arc::new(DiffSet {
                        files: model.files().iter().map(|file| file.diff().clone()).collect(),
                        truncated: model.truncated(),
                    });
                    if change == Change::Staged {
                        shown.staged = diff;
                    } else {
                        shown.unstaged = diff;
                    }
                    let snapshot = Arc::new(shown);
                    snapshot_diff(w, s, &snapshot, change, &query.heading(), stat, complete);
                    model_error(w, s, &model);
                    snapshot
                } else {
                    w.line(&query.heading(), Some(s.faces().heading));
                    w.line("", None);
                    write_model(w, s, &model, stat);
                    Arc::clone(snapshot)
                };
                w.data(Arc::new(DiffDocument {
                    snapshot,
                    model,
                    query,
                }));
            }
        }
        Ok(())
    }
}

/// The file bodies to put into the document's snapshot. Commands build patches from that same copy.
pub(crate) struct OpenFile {
    change: Change,
    index: usize,
    file: Arc<ModelFile>,
}

impl OpenFile {
    pub(crate) fn install(&self, snapshot: &mut Arc<RepoSnapshot>) {
        let snapshot = Arc::make_mut(snapshot);
        let set = match self.change {
            Change::Staged => &mut snapshot.staged,
            Change::Unstaged => &mut snapshot.unstaged,
            Change::Untracked => return,
        };
        Arc::make_mut(set).files[self.index] = self.file.diff().clone();
    }
}

/// A file is folded by default when no patch was read. Only an explicit expansion reads it.
fn opened<'a>(
    vis: &visibility::VisibilitySnapshot,
    group: &str,
    files: impl Iterator<Item = &'a FileDiff>,
) -> Vec<usize> {
    let parent = if group.is_empty() {
        0
    } else {
        SectionWriter::section_key(0, group, "", 0)
    };
    if parent != 0 && vis.hidden_at(parent, 1) == Some(true) {
        return Vec::new();
    }
    files
        .enumerate()
        .filter(|(_, f)| f.is_deferred())
        .filter_map(|(i, f)| {
            let name = sections::path_identity(&f.path);
            let key = SectionWriter::section_key(parent, "file", &name, 0);
            (vis.hidden_at(key, if parent == 0 { 1 } else { 2 }) == Some(false)).then_some(i)
        })
        .collect()
}

/// Cache expanded patches in the model. The shared repository snapshot stays immutable.
pub(crate) async fn open_files(
    core: &AsyncCx,
    b: BufferId,
    repo: &RepoHandle,
    snapshot: &Arc<RepoSnapshot>,
    mode: &str,
) -> Result<Vec<OpenFile>, CmdError> {
    let status = status::is_status_mode(mode);
    if !(sections::is_patch_view(mode)
        || status && (snapshot.unstaged.truncated || snapshot.staged.truncated))
    {
        return Ok(Vec::new());
    }
    let (vis, groups, changes) = core.update(|cx| {
        let ed = cx.editor();
        let mut groups = Vec::new();
        let mut changes = Vec::new();
        if status {
            changes.extend([("unstaged", Change::Unstaged), ("staged", Change::Staged)]);
        } else if mode == crate::stash::STASH_MODE {
            for (ty, group) in ["unstaged", "staged", "untracked"]
                .into_iter()
                .zip(crate::stash::groups(ed, b))
            {
                if let Some(group) = group.filter(|g| g.model.truncated()) {
                    groups.push((ty, Arc::clone(&group.model)));
                }
            }
        } else {
            // Expanding the old document here can hold up an unrelated visit.
            let model = match state_of(ed, b) {
                Some(state) => match state.requested().effective() {
                    DiffSpec::Query(_) => state.loaded.for_render(),
                    DiffSpec::Staged => {
                        changes.push(("", Change::Staged));
                        None
                    }
                    DiffSpec::Unstaged => {
                        changes.push(("", Change::Unstaged));
                        None
                    }
                },
                None => revision::model_for_render(ed, b),
            };
            if let Some(model) = model.filter(|m| m.truncated()) {
                groups.push(("", model));
            }
        }
        (visibility::snapshot(ed, b), groups, changes)
    })?;
    let cancel = CancelToken::quit_scoped(&core.services().interrupt.quit);
    for (ty, model) in groups {
        let files = model.files();
        for index in opened(&vis, ty, files.iter().map(|f| f.diff())) {
            model
                .load_file(repo, index, cancel.clone())
                .await
                .map_err(sections::git_error)?;
        }
    }
    let mut patches = Vec::new();
    for (ty, change) in changes {
        let Some(set) = sections::diff_of(snapshot, change).filter(|set| set.truncated) else {
            continue;
        };
        let indices = opened(&vis, ty, set.files.iter());
        if indices.is_empty() {
            continue;
        }
        let Some((generation, source)) = diff_look::snapshot_source(snapshot, change) else {
            continue;
        };
        let models = core.update(models)?;
        let root = repo.paths().worktree.clone();
        let snapshot = Arc::clone(snapshot);
        let model = core
            .services()
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |_| {
                let set = sections::diff_of(&snapshot, change)?;
                Some(models.of_set(&root, generation, source, set))
            })
            .await
            .map_err(|_| CmdError::Cancelled)?;
        let Some(model) = model.filter(|m| m.generation() == generation) else {
            continue;
        };
        for index in indices {
            model
                .load_file(repo, index, cancel.clone())
                .await
                .map_err(sections::git_error)?;
            if let Some(file) = model
                .file(index)
                .filter(|f| f.diff().path == set.files[index].path)
            {
                patches.push(OpenFile { change, index, file });
            }
        }
    }
    Ok(patches)
}

fn snapshot_diff(
    w: &mut SectionWriter,
    s: &Sections,
    snapshot: &Arc<RepoSnapshot>,
    change: Change,
    title: &str,
    stat: bool,
    complete: bool,
) {
    w.line(title, Some(s.faces().heading));
    w.line("", None);
    let Some(diff) = sections::diff_of(snapshot, change) else {
        return;
    };
    if stat {
        let stats: Vec<Stat> = diff
            .files
            .iter()
            .enumerate()
            .map(|(file, f)| Stat {
                name: stat_name(f),
                counts: (!f.is_deferred()).then(|| stat_of(f)),
                item: sections::SectionData::item(snapshot, What::File { change, file }),
            })
            .collect();
        diffstat(w, s, &stats, complete);
    }
    for file in 0..diff.files.len() {
        s.file(w, snapshot, change, file, false);
    }
}

fn stat_name(diff: &FileDiff) -> String {
    match &diff.orig {
        Some(orig) => format!("{orig} => {}", diff.path),
        None => diff.path.to_string(),
    }
}

struct Stat {
    name: String,
    /// Omit line totals until every patch has counts.
    counts: Option<(u32, u32)>,
    item: Item,
}

pub(crate) fn write_log_stats(w: &mut SectionWriter, s: &Sections, diff: &DiffSet) {
    let stats: Vec<_> = diff
        .files
        .iter()
        .map(|file| Stat {
            name: stat_name(file),
            counts: (!file.is_deferred()).then(|| ned_git::diff_model::stat_of(file)),
            item: FileStat {
                path: file.path.clone(),
                orig: file.orig.clone(),
            }
            .item(),
        })
        .collect();
    diffstat(w, s, &stats, true);
}

fn diffstat(w: &mut SectionWriter, s: &Sections, stats: &[Stat], complete: bool) {
    if stats.is_empty() {
        return;
    }
    let faces = *s.faces();
    let (plus_face, minus_face) = s.style().stat_faces();
    let name_width = stats
        .iter()
        .map(|stat| stat.name.chars().count())
        .max()
        .unwrap_or(0);
    let most = stats
        .iter()
        .filter_map(|stat| stat.counts.map(|(a, r)| a + r))
        .max()
        .unwrap_or(0);
    let count_width = most.to_string().len();
    w.section_with(SectionSpec::new("diffstat", ""), |w| {
        if complete {
            w.heading(&summary(stats.iter().map(|s| s.counts)), Some(faces.file_heading));
        } else {
            // Keep the same parent for file navigation without claiming a total.
            w.heading("", None);
        }
        for stat in stats {
            let spec = SectionSpec::new("stat-file", &stat.name).item(stat.item.clone());
            w.section_with(spec, |w| {
                let name = &stat.name;
                let Some((a, r)) = stat.counts else {
                    w.heading(name, None);
                    return;
                };
                let (plus, minus) = bar(a, r, most);
                w.insert(&format!("{name:<name_width$} | {:>count_width$} ", a + r), None);
                w.insert(&"+".repeat(plus), Some(plus_face));
                w.insert(&"-".repeat(minus), Some(minus_face));
                w.heading("", None);
            });
        }
        w.line("", None);
    });
}

pub(crate) fn summary(mut counts: impl ExactSizeIterator<Item = Option<(u32, u32)>>) -> String {
    let files = counts.len();
    let (added, removed) = counts
        .try_fold((0, 0), |(a, r), count| count.map(|(x, y)| (a + x, r + y)))
        .unwrap_or_default();
    let plural = |n: u64| if n == 1 { "" } else { "s" };
    let mut line = format!("{files} file{} changed", plural(files as u64));
    if added > 0 {
        line.push_str(&format!(", {added} insertion{}(+)", plural(added.into())));
    }
    if removed > 0 {
        line.push_str(&format!(", {removed} deletion{}(-)", plural(removed.into())));
    }
    line
}

/// Match Git's diffstat scaling.
fn bar(added: u32, removed: u32, most: u32) -> (usize, usize) {
    const WIDTH: u32 = 40;
    let total = added + removed;
    if most <= WIDTH || total == 0 {
        return (added as usize, removed as usize);
    }
    let scaled = (total * WIDTH).div_ceil(most).max(1);
    let plus = (added * scaled).div_ceil(total).min(scaled);
    (plus as usize, (scaled - plus) as usize)
}

pub(crate) fn write_diff(
    w: &mut SectionWriter,
    faces: &Faces,
    hunk_map: KeymapId,
    diff: &Arc<DiffSet>,
    appliable: bool,
) {
    for (i, file) in diff.files.iter().enumerate() {
        let spec = file_spec(file);
        w.section_with(spec, |w| {
            w.heading(&status::file_heading(file), Some(faces.file_heading));
            write_hunks(w, faces, hunk_map, file, appliable.then_some((diff, i)));
        });
    }
}

fn file_spec(file: &FileDiff) -> SectionSpec {
    let stat = FileStat {
        path: file.path.clone(),
        orig: file.orig.clone(),
    };
    SectionSpec::new("file", &sections::path_identity(&file.path))
        .hidden(file.is_deferred())
        .stamp(stat.stamp())
        .item(stat.item())
}

fn write_hunks(
    w: &mut SectionWriter,
    faces: &Faces,
    hunk_map: KeymapId,
    file: &FileDiff,
    patch: Option<(&Arc<DiffSet>, usize)>,
) {
    for (j, hunk) in file.hunks.iter().enumerate() {
        let header = String::from_utf8_lossy(file.hunk_header(hunk))
            .trim_end()
            .to_owned();
        let mut spec = SectionSpec::new("hunk", &format!("+{}", hunk.new.0)).keymap(hunk_map);
        if let Some((diff, i)) = patch {
            let (item, stamp) = PatchHunk::item(diff, i, j);
            spec = spec.item(item).stamp(stamp);
        }
        w.section_with(spec, |w| {
            w.heading(&header, Some(faces.hunk_heading));
            for line in file.hunk_lines(hunk) {
                let face = match line.kind {
                    LineKind::Added => faces.added,
                    LineKind::Removed => faces.removed,
                    LineKind::Context | LineKind::NoNewline => faces.context,
                };
                w.line(&String::from_utf8_lossy(line.text), Some(face));
            }
        });
    }
}

pub(crate) fn write_model(w: &mut SectionWriter, s: &Sections, model: &DiffModel, stat: bool) {
    w.stamp_with(ModelItem::stamp);
    let complete = model.progress().succeeded;
    let files = model.files();
    if stat {
        let stats: Vec<Stat> = files
            .iter()
            .enumerate()
            .map(|(i, f)| Stat {
                name: stat_name(f.diff()),
                counts: (!f.diff().is_deferred()).then(|| f.stat()),
                item: ModelItem::item(Part::Stat { file: i }),
            })
            .collect();
        diffstat(w, s, &stats, complete);
    }
    for (i, file) in files.iter().enumerate() {
        model_file(w, s, i, file);
    }
    model_error(w, s, model);
}

fn model_error(w: &mut SectionWriter, s: &Sections, model: &DiffModel) {
    if let Some(error) = model.error() {
        w.line(&format!("git failed: {error}"), Some(s.faces().error));
    }
}

/// The core uses the line estimate to show a stub for bodies over 5,000 lines.
pub(crate) fn model_file(w: &mut SectionWriter, s: &Sections, i: usize, file: &Arc<ModelFile>) {
    let diff = file.diff();
    let spec = s
        .file_spec(&sections::path_identity(&diff.path))
        .hidden(diff.is_deferred())
        .item(ModelItem::item(Part::File { file: i }));
    let lines = status::body_lines(diff);
    let style = s.style().clone();
    let hunk_map = s.hunk_map();
    let file = Arc::clone(file);
    w.section_with(spec, |w| {
        w.heading(&status::file_heading(diff), Some(s.faces().file_heading));
        w.lazy(
            lines,
            Arc::new(move |w: &mut SectionWriter| {
                let diff = file.diff();
                status::pseudo_hunks(w, &style, hunk_map, diff, |part| {
                    ModelItem::item(Part::Hunk { file: i, part })
                });
                for (n, hunk) in diff.hunks.iter().enumerate() {
                    let value = format!("-{},{} +{},{}", hunk.old.0, hunk.old.1, hunk.new.0, hunk.new.1);
                    let spec = SectionSpec::new("hunk", &value)
                        .keymap(hunk_map)
                        .item(DiffItem::item(
                            Part::Hunk {
                                file: i,
                                part: HunkPart::Hunk(n),
                            },
                            style.paired(diff),
                        ));
                    w.section_with(spec, |w| style.hunk(w, diff, hunk));
                }
            }),
        );
    });
}

pub fn open_diff(cx: &mut Cx<'_>, repo: &RepoHandle, spec: DiffSpec) -> Result<BufferId, CmdError> {
    open_diff_with(cx, repo, spec, DiffArgs::git_default())
}

pub fn open_diff_with(
    cx: &mut Cx<'_>,
    repo: &RepoHandle,
    spec: DiffSpec,
    args: DiffArgs,
) -> Result<BufferId, CmdError> {
    let b = match sections::find_view(cx.editor(), repo, DIFF_MODE) {
        Some(b) => b,
        None => new_diff_buffer(cx, repo)?,
    };
    let state = state_of(cx.editor(), b).ok_or_else(|| CmdError::user("Not a diff buffer"))?;
    if state.request(repo, DiffRequest::new(spec, args)) {
        sections::request_render(cx.editor(), b);
    }
    sections::show_read(cx, b, Visit::Other)?;
    Ok(b)
}

fn show_with(cx: &mut Cx<'_>, repo: &RepoHandle, b: BufferId, state: &DiffState, next: DiffRequest) {
    sections::abandon_read(cx.editor(), b);
    if state.request(repo, next) {
        sections::replace_read(cx.editor(), b);
    }
}

fn state_of(ed: &Editor, b: BufferId) -> Option<Arc<DiffState>> {
    Some(Arc::clone(&ed.buffers.get(b)?.ext.get::<DiffBuffer>()?.state))
}

pub(crate) fn shows_staged(ed: &Editor, b: BufferId) -> bool {
    state_of(ed, b).is_some_and(|state| match state.shown.lock().effective() {
        DiffSpec::Staged => true,
        DiffSpec::Unstaged => false,
        DiffSpec::Query(query) => query.live == Some(Change::Staged),
    })
}

pub(crate) fn shown_revision(ed: &Editor, b: BufferId) -> Option<Arc<str>> {
    let query = query_of(ed, b)?;
    let (old, new) = &query.revs;
    let rev = if query.worktree { old } else { new };
    // `{index}` and `{worktree}` name no revision.
    (!rev.starts_with('{')).then(|| Arc::clone(rev))
}

fn new_diff_buffer(cx: &mut Cx<'_>, repo: &RepoHandle) -> Result<BufferId, CmdError> {
    let loaded = Loaded::new(models(cx));
    let state = Arc::new(DiffState {
        pending: Mutex::default(),
        shown: Mutex::new(DiffRequest::new(DiffSpec::Unstaged, DiffArgs::git_default())),
        loaded: Arc::clone(&loaded),
    });
    let view = DiffView {
        sections: Sections::new(cx.editor(), repo)?,
        state: Arc::clone(&state),
    };
    let name = format!("diff: {}", status::repo_name(repo));
    let b = sections::create_view(cx, repo, &name, Arc::new(view))?;
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.ext.insert(DiffBuffer { state });
    }
    follow(cx, b, &loaded, "git-diff-follow");
    Ok(b)
}

/// Give the message its own ordinary diff buffer. A split it borrows may
/// already contain this repository's diff, with its own range and folds.
pub(crate) fn preview_commit(
    cx: &mut Cx<'_>,
    message: BufferId,
    repo: &RepoHandle,
    query: Query,
    mut args: DiffArgs,
) -> CmdResult {
    // Keep presentation settings, but never silently omit part of a commit.
    args.0
        .retain(|arg| !arg.starts_with("--ignore-") && !matches!(&**arg, "-b" | "-w"));
    let b = new_diff_buffer(cx, repo)?;
    let state = state_of(cx.editor(), b).ok_or(CmdError::Cancelled)?;
    show_with(
        cx,
        repo,
        b,
        &state,
        DiffRequest::new(DiffSpec::Query(query), args),
    );
    sections::preview(cx, b, message)
}

/// Use the repository's object format, including before its first commit.
pub(crate) async fn empty_tree(repo: &RepoHandle, stop: &CancelToken) -> Result<String, CmdError> {
    let empty =
        GitInvocation::read(["hash-object", "-t", "tree", "--stdin"]).input(Input::Bytes(Default::default()));
    let out = repo
        .run(empty, stop.clone())
        .await
        .and_then(|out| out.checked("hash-object"))
        .map_err(sections::git_error)?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub(crate) async fn pending_query(
    repo: &RepoHandle,
    pending: Option<ned_core::edit_session::GitCommit>,
    stop: &CancelToken,
) -> Result<Query, CmdError> {
    let Some(commit) = pending else {
        // A manually visited message or an older editor has no prepared tree.
        return Ok(Query {
            title: "Current index (pending commit unavailable)".into(),
            live: None,
            ..DiffSpec::Staged.query()
        });
    };
    // Only immutable object ids from the editor can become Git arguments.
    if !revision::is_full_oid(&commit.tree)
        || commit
            .head
            .as_deref()
            .is_some_and(|head| !revision::is_full_oid(head))
    {
        return Err(CmdError::user("Invalid object id in the commit preview"));
    }
    let (base, title) = match (commit.amend, commit.head) {
        (Some(true), Some(head)) => (
            crate::rebase::first_parent(repo, &head, "HEAD").await?,
            "Changes in amended commit",
        ),
        (Some(true), None) => return Err(CmdError::user("Missing commit to amend")),
        (Some(false), head) => (head, "Staged changes"),
        (None, head) => (head, "Prepared index against HEAD (commit type unknown)"),
    };
    let base = match base {
        Some(oid) => oid,
        None => empty_tree(repo, stop).await?,
    };
    // Reword, message-only fixups and --all each supply their own index.
    // Keep both endpoints in the query for refresh and deferred file reads.
    Ok(Query {
        depends: Scopes::empty(),
        ..Query::new(
            &["diff", "--ignore-submodules=none", &base, &commit.tree, "--"],
            title,
            false,
            (&base, &commit.tree),
        )
    })
}

pub(crate) async fn repo_here(core: &AsyncCx, inv: &Invocation) -> Result<RepoHandle, CmdError> {
    crate::menus::repository(core, inv).await
}

pub(crate) fn diff_args(core: &AsyncCx, inv: &Invocation) -> Result<DiffArgs, CmdError> {
    let args = commit::menu_value(core, inv, DIFF_MENU)?;
    Ok(args.map_or_else(DiffArgs::git_default, DiffArgs::new))
}

pub(crate) fn diff_default(core: &AsyncCx) -> Result<DiffArgs, CmdError> {
    Ok(commit::menu_default(core, DIFF_MENU, None)?.map_or_else(DiffArgs::git_default, DiffArgs::new))
}

fn show_diff(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle, spec: DiffSpec) -> CmdResult {
    let args = diff_args(core, inv)?;
    core.update(|cx| open_diff_with(cx, repo, spec, args).map(drop))?
}

async fn diff_menu(core: AsyncCx, _inv: Invocation, _args: Args) -> CmdResult {
    commit::open_menu(core, DIFF_MENU).await
}

fn refresh_args(ed: &Editor, b: BufferId) -> Option<DiffArgs> {
    state_of(ed, b)
        .map(|state| state.requested().args)
        .or_else(|| revision::args_of(ed, b))
}

async fn diff_refresh(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let fallback = core.read(|r| {
        if ned_core::menu::engine::has_override(r, DIFF_REFRESH_MENU) {
            return None;
        }
        refresh_args(r.editor(), inv.buffer)
    })?;
    match fallback {
        Some(args) => commit::open_menu_with(core, DIFF_REFRESH_MENU, args.0).await,
        None => commit::open_menu(core, DIFF_REFRESH_MENU).await,
    }
}

fn refresh_buffer(cx: &mut Cx<'_>, repo: &RepoHandle, b: BufferId, args: DiffArgs) {
    if let Some(state) = state_of(cx.editor(), b) {
        let mut next = state.requested();
        next.args = args;
        show_with(cx, repo, b, &state, next);
    } else {
        revision::refresh_with(cx, repo, b, args);
    }
}

/// `None` affects only this buffer. `Some(save)` also sets the menu default, optionally on disk.
async fn refresh_with(core: AsyncCx, inv: Invocation, defaults: Option<bool>) -> CmdResult {
    let repo = repo_here(&core, &inv).await?;
    let given = crate::menus::refresh_value(&core, &inv, DIFF_REFRESH_MENU)?;
    if defaults.is_some() {
        commit::ensure_menus(&core)?;
    }
    core.update(|cx| {
        let b = inv.buffer;
        let own = refresh_args(cx.editor(), b)
            .ok_or_else(|| CmdError::user("Only a diff or revision buffer has diff arguments"))?;
        let args = given.map_or(own, DiffArgs::new);
        refresh_buffer(cx, &repo, b, args.clone());
        match defaults {
            Some(save) => ned_core::menu::engine::set_defaults(cx, DIFF_MENU, args.menu(), save),
            None => Ok(()),
        }
    })?
}

async fn diff_unstaged(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repo_here(&core, &inv).await?;
    show_diff(&core, &inv, &repo, DiffSpec::Unstaged)
}

async fn diff_staged(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repo_here(&core, &inv).await?;
    show_diff(&core, &inv, &repo, DiffSpec::Staged)
}

async fn diff_worktree(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repo_here(&core, &inv).await?;
    show_worktree_diff(&core, &inv, &repo, Arc::from("HEAD"))
}

async fn diff_worktree_revision(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repo_here(&core, &inv).await?;
    let rev = revision::read_rev(&core, &inv, &repo, "Diff working tree and commit: ", Some("HEAD")).await?;
    show_worktree_diff(&core, &inv, &repo, rev)
}

fn show_worktree_diff(core: &AsyncCx, inv: &Invocation, repo: &RepoHandle, rev: Arc<str>) -> CmdResult {
    let title = format!("Changes from {rev} to working tree");
    let query = Query::new(&["diff", &rev, "--"], &title, true, (&rev, "{worktree}"));
    show_diff(core, inv, repo, DiffSpec::Query(query))
}

async fn diff_range(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repo_here(&core, &inv).await?;
    let range = revision::read_rev(&core, &inv, &repo, "Diff for range: ", None).await?;
    show_diff(&core, &inv, &repo, DiffSpec::Query(range_query(&range)))
}

/// The two ends and whether the diff starts at their merge base. An empty end means HEAD.
fn range_ends(range: &str) -> Option<(&str, &str, bool)> {
    let three = range.split_once("...");
    let (from, to) = three.or_else(|| range.split_once(".."))?;
    let from = if from.is_empty() { "HEAD" } else { from };
    let to = if to.is_empty() { "HEAD" } else { to };
    Some((from, to, three.is_some()))
}

/// A single pathspec hides the source of a rename. Ask for the rename pairs before narrowing.
async fn rename_in(
    repo: &RepoHandle,
    path: &RepoPath,
    args: &[OsString],
    cancel: &CancelToken,
) -> Result<Option<RepoPath>, CmdError> {
    let raw = crate::menus::read_git_bytes_with_cancel(repo, args, cancel.clone()).await?;
    Ok(ned_git::diff_model::name_status(&raw)
        .into_iter()
        .find(|file| &file.path == path && file.status == FileStatus::Renamed)
        .and_then(|file| file.orig))
}

/// Staged actions follow Git's configured rename policy, including diff.renames=false.
pub(crate) async fn staged_rename_from(
    repo: &RepoHandle,
    path: &RepoPath,
    cancel: &CancelToken,
) -> Result<Option<RepoPath>, CmdError> {
    let names = DiffSpec::Staged.query().with_flags(&[
        "--no-ext-diff",
        "--no-textconv",
        "--name-status",
        "-z",
        "--diff-filter=R",
    ]);
    rename_in(repo, path, &names.args, cancel).await
}

pub(crate) async fn rename_from(
    repo: &RepoHandle,
    path: &RepoPath,
    revisions: &[&str],
    cancel: &CancelToken,
) -> Result<Option<RepoPath>, CmdError> {
    let args: Vec<_> = [
        "diff",
        "--no-ext-diff",
        "--name-status",
        "-z",
        "--find-renames",
        "--diff-filter=R",
    ]
    .into_iter()
    .chain(revisions.iter().copied())
    .chain(["--"])
    .map(OsString::from)
    .collect();
    rename_in(repo, path, &args, cancel).await
}

/// For `A...B` the old side is the merge base.
pub fn range_query(range: &str) -> Query {
    match range_ends(range) {
        Some((from, to, three)) => {
            let old = if three {
                format!("{}{from} {to}", revision::MERGE_BASE)
            } else {
                from.to_owned()
            };
            Query::new(
                &["diff", range, "--"],
                &format!("Changes in {range}"),
                false,
                (&old, to),
            )
        }
        None => Query::new(
            &["diff", range, "--"],
            &format!("Changes from {range} to working tree"),
            true,
            (range, "{worktree}"),
        ),
    }
}

pub(crate) fn root_query(oid: &str, title: &str) -> Query {
    Query::new(
        &["show", "--format=", "-p", "--root", oid, "--"],
        title,
        false,
        (&format!("{oid}^"), oid),
    )
}

/// Only a verified root can be compared with an empty tree.
async fn commit_diff(repo: &RepoHandle, rev: &str, has_parent: bool) -> Result<Query, CmdError> {
    let range = format!("{rev}^..{rev}");
    if !has_parent {
        let oid = if revision::is_full_oid(rev) {
            rev.to_owned()
        } else {
            crate::safety::chosen_commit(repo, rev).await?
        };
        if crate::rebase::first_parent(repo, &oid, rev).await?.is_none() {
            return Ok(root_query(&oid, &format!("Changes in {range}")));
        }
    }
    Ok(range_query(&range))
}

async fn diff_dwim(core: AsyncCx, inv: Invocation, args: Args) -> CmdResult {
    let (value, staged) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let Some(view) = ed.views.get(inv.view) else {
            return (None, false);
        };
        let (b, head) = (view.buffer, view.sels.primary().head);
        let staged = sections::data_at(ed, b, head).is_some_and(|(_, data)| {
            matches!(
                data.what,
                What::File {
                    change: Change::Staged,
                    ..
                } | What::Hunk {
                    change: Change::Staged,
                    ..
                }
            )
        });
        (sections::value_at(ed, b, head), staged)
    })?;
    match value {
        Some(value) if staged || value.kind == sections::SectionKind::Staged => {
            diff_staged(core, inv, args).await
        }
        Some(sections::SectionValue { rev: Some(rev), .. }) => {
            let repo = repo_here(&core, &inv).await?;
            let known =
                core.read(|r| crate::log::lists_parent(r.editor(), inv.buffer, &repo.snapshot(), &rev))?;
            let query = commit_diff(&repo, &rev, known).await?;
            show_diff(&core, &inv, &repo, DiffSpec::Query(query))
        }
        _ => diff_unstaged(core, inv, args).await,
    }
}

async fn diff_buffer_file(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repo_here(&core, &inv).await?;
    let relative = if core.read(|r| sections::ui_buffer(r.editor(), inv.buffer).is_some())? {
        crate::pickers::read_tracked_file(&core, &inv, &repo, "Diff file").await?
    } else {
        crate::point::AtPoint::read(&core, &inv)?
            .relative_file(&repo.paths().worktree)
            .ok_or_else(|| CmdError::user("No repository file at point"))?
    };
    let query = range_query("HEAD").with_files(&[relative.to_os_string()]);
    show_diff(&core, &inv, &repo, DiffSpec::Query(query))
}

pub(crate) fn visited_file(core: &AsyncCx, inv: &Invocation) -> Result<PathBuf, CmdError> {
    core.read(|r| {
        r.editor()
            .buffers
            .get(inv.buffer)
            .and_then(|b| b.file.as_ref().map(|f| f.path.clone()))
    })?
    .ok_or_else(|| CmdError::user("Buffer isn't visiting a file"))
}

/// A file's worktree-relative Git path, using the same host spelling as repository discovery.
pub(crate) fn repo_path(repo: &RepoHandle, path: &Path) -> Result<RepoPath, CmdError> {
    let relative = sections::relative_path(repo, path)?;
    ned_git::blobs::repo_path(&relative).map_err(sections::git_error)
}

fn refine_hunk(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let view = ed
        .views
        .get(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?;
    let (b, head) = (view.buffer, view.sels.primary().head);
    if sections::ui_buffer(ed, b).is_some() {
        return if diff_look::refine_at(cx, b, head) {
            Ok(())
        } else {
            Err(CmdError::user("No hunk at point"))
        };
    }
    refine_plain(cx, b, head)
}

/// Corresponds to `diff-refine-hunk` in `diff-mode`.
/// The worker's highlight ranges are valid only for the buffer version it read.
fn refine_plain(cx: &mut Cx<'_>, b: BufferId, pos: Pos) -> CmdResult {
    let cpu = cx.services().cpu.clone();
    let ed = cx.editor();
    let (plus, minus) = diff_look::refine_faces(ed).ok_or_else(|| CmdError::user("git is not set up"))?;
    let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
    let (text, version) = (buffer.text().clone(), buffer.version());
    cx.spawn(TaskScope::Detached, "diff-refine-hunk", move |core| {
        Box::pin(async move {
            let refined = cpu
                .run(Prio::Interactive, CancelToken::detached(), move |_| {
                    diff_look::refine_text(&text, pos)
                })
                .await;
            let _ = core.update(|cx| {
                let ed = cx.editor();
                let Ok(Some((added, removed))) = refined else {
                    ed.report_error("diff", &CmdError::user("No hunk at point"));
                    return;
                };
                if ed.buffers.get(b).is_none_or(|buffer| buffer.version() != version) {
                    return;
                }
                let ns = ned_core::decor::namespace(ed, diff_look::REFINE_NAMESPACE);
                let decos = added
                    .into_iter()
                    .map(|r| Decoration::highlight(r, plus))
                    .chain(removed.into_iter().map(|r| Decoration::highlight(r, minus)))
                    .collect();
                ed.flush(b);
                if let Some(buffer) = ed.buffers.get_mut(b) {
                    buffer.derived().decor.extend(ns, decos);
                }
            });
        })
    });
    Ok(())
}

fn hunk_next(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    hunk_motion(cx, inv, true)
}

fn hunk_previous(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    hunk_motion(cx, inv, false)
}

fn hunk_motion(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let ed = cx.editor();
    let view = ed
        .views
        .get(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?;
    let text = ed
        .buffers
        .get(view.buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?
        .text();
    let here = text.line_of(view.sels.primary().head);
    let is_hunk = |l: u32| text.slice(text.line_range(l)).to_cow().starts_with("@@");
    let target = if forward {
        (here + 1..text.line_count()).find(|&l| is_hunk(l))
    } else {
        (0..here).rev().find(|&l| is_hunk(l))
    };
    let line = target.ok_or_else(|| {
        CmdError::user(if forward {
            "No next hunk"
        } else {
            "No previous hunk"
        })
    })?;
    let at = text.line_range(line).start;
    let view = cx
        .editor()
        .views
        .get_mut(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?;
    let primary = view.sels.primary_index();
    view.sels.set(primary, Selection::at(at));
    Ok(())
}

struct DiffFile {
    heading: (String, Pos),
}

fn ancestors<'t>(table: &'t IdentityTable, n: &'t Node) -> impl Iterator<Item = &'t Node> + 't {
    std::iter::successors(n.parent.and_then(|p| table.get(p)), |up| {
        up.parent.and_then(|p| table.get(p))
    })
}

fn shown_files(table: &IdentityTable) -> impl Iterator<Item = (u32, &Node)> + '_ {
    table
        .iter()
        .filter(|(_, n)| &*n.ty == "file" && ancestors(table, n).all(|up| !up.hidden))
}

fn diff_files(ed: &Editor, b: BufferId) -> Vec<DiffFile> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let Some(state) = buffer.ext.get::<SectionState>() else {
        return Vec::new();
    };
    let (table, text) = (state.table(), buffer.text());
    let start = |i: u32| {
        let key = state.item_of(i)?;
        buffer.items.range(key).map(|r| r.start)
    };
    let heading = |n: &Node| {
        let heading = text.slice(n.heading.clone()).to_cow();
        heading.lines().next().unwrap_or_default().trim_end().to_owned()
    };
    let mut files: Vec<DiffFile> = shown_files(table)
        .filter_map(|(i, n)| {
            Some(DiffFile {
                heading: (heading(n), start(i)?),
            })
        })
        .collect();
    files.sort_by_key(|f| f.heading.1);
    files
}

fn shows_files(ed: &Editor, b: BufferId, n: usize) -> bool {
    ed.buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<SectionState>())
        .is_some_and(|state| shown_files(state.table()).nth(n.saturating_sub(1)).is_some())
}

fn next_file(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    file_motion(cx, inv, true)
}

fn previous_file(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    file_motion(cx, inv, false)
}

/// `diff-file-prev` reaches the current file's heading first from inside a hunk.
fn file_motion(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let ed = cx.editor();
    let (b, head) = ed
        .views
        .get(inv.view)
        .map(|v| (v.buffer, v.sels.primary().head))
        .ok_or_else(|| CmdError::user("No window"))?;
    let starts: Vec<Pos> = diff_files(ed, b).iter().map(|file| file.heading.1).collect();
    let found = if forward {
        starts.iter().find(|&&start| start > head)
    } else {
        starts.iter().rfind(|&&start| start < head)
    };
    let &at = found.ok_or_else(|| {
        CmdError::user(if forward {
            "No next file"
        } else {
            "No previous file"
        })
    })?;
    if let Some(view) = ed.views.get_mut(inv.view) {
        let primary = view.sels.primary_index();
        view.sels.set(primary, Selection::at(at));
    }
    Ok(())
}

fn shows_diff(ed: &Editor, b: BufferId) -> bool {
    ed.buffers.get(b).is_some_and(|buffer| {
        [DIFF_MODE, revision::REVISION_MODE]
            .iter()
            .any(|mode| ed.reg.modes.id(mode) == Some(buffer.major))
    })
}

struct GitIndex;

impl SymbolsSource for GitIndex {
    fn name(&self) -> &str {
        "git-sections"
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool {
        sections::ui_buffer(ed, buffer).is_some()
            && if shows_diff(ed, buffer) {
                shows_files(ed, buffer, 1)
            } else {
                ed.buffers
                    .get(buffer)
                    .and_then(|b| b.ext.get::<SectionState>())
                    .is_some_and(|state| state.table().iter().any(|(_, n)| (1..=2).contains(&n.depth)))
            }
    }

    fn items(
        &self,
        cx: &mut Cx<'_>,
        buffer: BufferId,
        sink: CandidateSink,
        _: CancelToken,
    ) -> Result<(), CmdError> {
        let at = |pos: Pos| Target::Location {
            file: FileRef::Buffer(buffer),
            at: LocPos::Byte(pos),
            end: None,
        };
        let ed = cx.editor();
        let batch = if shows_diff(ed, buffer) {
            diff_files(ed, buffer)
                .into_iter()
                .map(|file| {
                    let (label, pos) = file.heading;
                    Candidate::new(label).with_target(at(pos))
                })
                .collect()
        } else {
            crate::extras::section_headings(ed, buffer)
                .into_iter()
                .filter_map(|(label, _, pos)| Some(Candidate::new(label).with_target(at(pos?))))
                .collect()
        };
        cx.spawn(TaskScope::Detached, "git.imenu", move |_| {
            Box::pin(async move {
                // Moving on to another session closes the stream.
                let _ = sink.push(CandidateBatch(batch)).await;
                sink.close();
            })
        });
        Ok(())
    }
}

async fn visit(core: AsyncCx, b: BufferId, how: Visit) -> CmdResult {
    let (order, key, found) = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let order = VisitOrder::begin(ed);
            let view = target::selected_window(ed)
                .and_then(|v| ed.views.get(v))
                .filter(|v| v.buffer == b)?;
            let head = view.sels.primary().head;
            let (key, _) = section_at(ed, b, head)?;
            let buffer = ed.buffers.get(b)?;
            let Some(found) = ModelItem::of(ed, b, buffer.items.get(key)?) else {
                return Some((order, key, Found::Plain(worktree_target(ed, b, head, key)?)));
            };
            let line_in = sections::hunk_row(ed, b, key, head)?;
            Some((order, key, Found::Model(found, line_in)))
        })?
        .ok_or_else(|| CmdError::user("Nothing to visit here"))?;
    let target = match found {
        Found::Plain(target) => target,
        Found::Model(found, line_in) => {
            let (file, place) = match found.part {
                Part::Stat { file } => return goto_file(&core, b, file),
                Part::Hunk {
                    file,
                    part: HunkPart::Hunk(hunk),
                } => {
                    let place = line_in
                        .paired
                        .unwrap_or_else(|| place_of(&found.model, file, hunk, line_in.unified));
                    (file, Some(place))
                }
                Part::Hunk {
                    file,
                    part: HunkPart::Rename,
                } => (file, Some((line_in.unified == 0, 1))),
                Part::File { file } | Part::Hunk { file, .. } => (file, None),
            };
            side_target(&core, order, b, key, &found.model, file, place).await?
        }
    };
    sections::visit_target(&core, order, b, key, target, how).await
}

enum Found {
    Model(ModelItem, sections::HunkRow),
    Plain(Target),
}

/// Returns (old side, line number). Row zero is the hunk header and targets the first change.
/// A deleted file has no new lines, so its header targets the old side.
fn place_of(model: &DiffModel, file: usize, hunk: usize, line_in: u32) -> (bool, u32) {
    let Some(rows) = model.file(file).and_then(|f| f.rows(hunk)) else {
        return (false, 1);
    };
    let first_new = rows.rows.iter().find_map(|r| r.new);
    let Some(i) = line_in.checked_sub(1) else {
        let mut changes = rows.rows.iter().skip_while(|r| r.kind == LineKind::Context);
        return match first_new {
            Some(first_new) => (false, changes.find_map(|r| r.new).unwrap_or(first_new)),
            None => (true, changes.find_map(|r| r.old).unwrap_or(1)),
        };
    };
    let first_new = first_new.unwrap_or(1);
    let Some(row) = rows.rows.get(i as usize) else {
        return (false, first_new);
    };
    match (row.kind, row.old, row.new) {
        (LineKind::Removed, Some(old), _) => (true, old),
        (_, _, Some(new)) => (false, new),
        _ => (false, first_new),
    }
}

/// A two-file comparison has no worktree-relative target.
pub(crate) fn worktree_target(ed: &Editor, b: BufferId, p: Pos, key: ItemKey) -> Option<Target> {
    let worktree = &sections::ui_buffer(ed, b)?.repo().paths().worktree;
    let buffer = ed.buffers.get(b)?;
    let item = buffer.items.get(key)?;
    if let Some(found) = ModelItem::of(ed, b, item) {
        if compares_files(found.model.source()) {
            return None;
        }
        let path = |file| Some(found.model.file(file)?.diff().path.under(worktree));
        return match found.part {
            Part::Hunk {
                file,
                part: HunkPart::Hunk(hunk),
            } => {
                let row = sections::hunk_row(ed, b, key, p)?;
                let (_, line) = place_of(&found.model, file, hunk, row.unified);
                Some(sections::location(FileRef::Path(path(file)?), line))
            }
            Part::Stat { file } | Part::File { file } | Part::Hunk { file, .. } => {
                Some(sections::file_target(ed, path(file)?))
            }
        };
    }
    let file_path = |file: ItemKey| Some(FileStat::of(buffer.items.get(file)?)?.path.under(worktree));
    if let Some(path) = file_path(key) {
        return Some(sections::file_target(ed, path));
    }
    let path = file_path(item.parent?)?;
    let (_, line) = plain_line(ed, b, p, key)?;
    Some(sections::location(FileRef::Path(path), line))
}

fn plain_line(ed: &Editor, b: BufferId, p: Pos, key: ItemKey) -> Option<(bool, u32)> {
    let buffer = ed.buffers.get(b)?;
    let text = buffer.text();
    let heading = text.line_of(buffer.items.range(key)?.start);
    let row = text.line_of(p).saturating_sub(heading);
    let line = |n: u32| text.slice(text.line_range(n)).to_string();
    let (old, new) = hunk_ranges(&line(heading))?;
    let kinds: Vec<LineKind> = (heading + 1..text.line_of(buffer.items.range(key)?.end))
        .map(|n| match line(n).as_bytes().first() {
            Some(b'+') => LineKind::Added,
            Some(b'-') => LineKind::Removed,
            Some(b'\\') => LineKind::NoNewline,
            _ => LineKind::Context,
        })
        .collect();
    Some(sections::row_line(&kinds, old, new, row))
}

pub(crate) fn side_revision<'a>(source: &DiffSource, query: Option<&'a Query>, old: bool) -> &'a str {
    match (query, old) {
        (Some(query), true) => &query.revs.0,
        (Some(query), false) => &query.revs.1,
        (None, true) if *source == DiffSource::Staged => "HEAD",
        (None, false) if source.new_side_is_worktree() => revision::WORKTREE,
        _ => revision::INDEX,
    }
}

/// Log patches are nested under the commit.
pub(crate) fn plain_position(
    ed: &Editor,
    b: BufferId,
    p: Pos,
    key: ItemKey,
) -> Option<(RepoPath, Arc<str>, u32)> {
    let items = &ed.buffers.get(b)?.items;
    let file = items.get(key)?.parent?;
    FileStat::of(items.get(file)?)?;
    let (old, line) = plain_line(ed, b, p, key)?;
    let (path, rev) = plain_side(ed, b, key, old)?;
    Some((path, rev, line.max(1)))
}

pub(crate) fn plain_side(ed: &Editor, b: BufferId, key: ItemKey, old: bool) -> Option<(RepoPath, Arc<str>)> {
    let buffer = ed.buffers.get(b)?;
    let item = buffer.items.get(key)?;
    let file = if FileStat::of(item).is_some() {
        item
    } else {
        buffer.items.get(item.parent?)?
    };
    let stat = FileStat::of(file)?;
    let path = stat.orig.as_ref().filter(|_| old).unwrap_or(&stat.path);
    let What::Commit(oid) = What::of(buffer.items.get(file.parent?)?)? else {
        return None;
    };
    let rev = if old {
        format!("{oid}^").into()
    } else {
        Arc::clone(oid)
    };
    Some((path.clone(), rev))
}

/// Returns (old start, (new start, new count)). Combined diffs are excluded.
/// In `@@ -old,count +new,count @@`, an omitted count means one line.
fn hunk_ranges(heading: &str) -> Option<(u32, (u32, u32))> {
    let range = |r: &str| match r.split_once(',') {
        Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
        None => Some((r.parse().ok()?, 1)),
    };
    let mut ranges = heading.strip_prefix("@@ -")?.split(' ');
    let (old, _) = range(ranges.next()?)?;
    let new = range(ranges.next()?.strip_prefix('+')?)?;
    Some((old, new))
}

pub(crate) fn goto_file(core: &AsyncCx, b: BufferId, file: usize) -> CmdResult {
    core.update(|cx| {
        let ed = cx.editor();
        let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
        let key = buffer
            .ext
            .get::<SectionState>()
            .and_then(|state| {
                shown_files(state.table()).find_map(|(node, _)| {
                    let key = state.item_of(node)?;
                    let item = buffer.items.get(key)?;
                    let found = matches!(What::of(item), Some(What::File { file: i, .. }) if *i == file)
                        || Part::of(item) == Some(&Part::File { file });
                    found.then_some(key)
                })
            })
            .ok_or_else(|| CmdError::user("The file is not shown"))?;
        let view = target::selected_window(ed).ok_or_else(|| CmdError::user("No window"))?;
        ned_core::list::grammar::goto_item(cx, view, b, key);
        Ok(())
    })?
}

/// During a refresh, map the displayed hunk's line to the current blob before visiting it.
async fn side_target(
    core: &AsyncCx,
    order: VisitOrder,
    b: BufferId,
    key: ItemKey,
    model: &DiffModel,
    file: usize,
    place: Option<(bool, u32)>,
) -> Result<Target, CmdError> {
    let entry = model
        .file(file)
        .ok_or_else(|| CmdError::user("Nothing to visit here"))?;
    let (old, line) = place.unwrap_or((entry.diff().status == FileStatus::Deleted, 1));
    // The displayed rows can predate a move while their replacement is loading.
    let repo = core
        .read(|r| sections::repo_of(r.editor(), b))?
        .ok_or_else(|| CmdError::user("Not a git buffer"))?;
    let worktree = &repo.paths().worktree;
    if compares_files(model.source()) {
        let Some([first, second]) = args_of(model).map(|args| file_args(args)) else {
            return Err(CmdError::user("Nothing to visit here"));
        };
        let path = compared_path(worktree, Path::new(if old { first } else { second }));
        return Ok(sections::location(FileRef::Path(path), line));
    }
    if !old && model.source().new_side_is_worktree() {
        let file = entry.diff().path.under(worktree);
        return Ok(sections::location(FileRef::Path(file), line));
    }
    let (blobs, query) = core
        .update(|cx| {
            let ed = cx.editor();
            let blobs = diff_look::blobs_of(ed, b)?;
            Some((blobs, query_at(ed, b, key)))
        })?
        .ok_or_else(|| CmdError::user("Not a git buffer"))?;
    let (blobs, closed) = blobs;
    // The user waits for this side: quit stops the read, the silence limit does not.
    let blobs = blobs.interactive();
    let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
    let diff = entry.diff();
    let path = match &diff.orig {
        Some(orig) if old => orig,
        _ => &diff.path,
    };
    let request = side_revision(model.source(), query.as_ref(), old);
    let (name, rev) = if matches!(request, "HEAD" | revision::INDEX) {
        sections::blob_side(&repo, request, path, old).await?
    } else {
        (revision::shown_name(request), request.to_owned())
    };
    let tree = match &query {
        Some(query) if old && rev.starts_with(revision::MERGE_BASE) => {
            query.old_rev(core, &repo, &quit).await?
        }
        _ => revision::visit_tree(&repo, &rev, &quit).await?,
    };
    let version = FileVersion {
        repo: &repo,
        path,
        name: &name,
        key: &rev,
        rev: &tree,
        purpose: Purpose::Visit,
        reader: None,
    };
    let mut line = line;
    let mut diffed: Option<Arc<str>> = None;
    let shown = revision::show_version(core, order, version, &quit, async || {
        if diffed.is_none() {
            let bytes = entry
                .stored_side(&blobs, !old, quit.clone())
                .await
                .map_err(sections::git_error)?;
            if let Some(bytes) = bytes {
                diffed = entry.stored_id(!old);
                return Ok(Some(BlobRead {
                    oid: diffed.clone(),
                    bytes,
                    lasting: false,
                }));
            }
            // A rename or mode change can omit the index line. A zero id means the side is absent.
            if diff.blobs().is_some()
                || matches!(
                    (diff.status, old),
                    (FileStatus::New, true) | (FileStatus::Deleted, false)
                )
            {
                return Err(CmdError::user("That side of the file does not exist"));
            }
        }
        let now = revision::read_blob(&repo, &tree, path, quit.clone()).await?;
        if let (Some(diffed), Some((_, from)), Some(to)) =
            (&diffed, place, now.as_ref().and_then(|now| now.oid.as_ref()))
        {
            let from = from.saturating_sub(1);
            line = 1 + revision::line_between(&repo, diffed, to, from, quit.clone()).await;
        }
        Ok(now)
    });
    let shown = tokio::select! {
        biased;
        () = closed.cancelled() => return Err(CmdError::Quit),
        result = shown => result?,
    };
    Ok(match shown {
        Some((blob, _)) => sections::location(FileRef::Buffer(blob), line),
        None => Target::Dir(revision::module_dir(core, &repo, &name, path).await?),
    })
}

pub(crate) fn query_at(ed: &Editor, b: BufferId, key: ItemKey) -> Option<Query> {
    query_of(ed, b).or_else(|| {
        let item = ed.buffers.get(b)?.items.get(key)?;
        Some(crate::stash::Group::of(ed, b, item)?.query.clone())
    })
}

pub(crate) fn query_of(ed: &Editor, b: BufferId) -> Option<Query> {
    let data = ed.buffers.get(b)?.ext.get::<SectionState>()?.data()?;
    if let Some(doc) = data.downcast_ref::<DiffDocument>() {
        return Some(doc.query.clone());
    }
    revision::query_of(ed, b)
}

pub(crate) fn compares_files(source: &DiffSource) -> bool {
    let DiffSource::Query { args, .. } = source else {
        return false;
    };
    ned_git::ops::DiffQuery::no_index(args)
}

pub(crate) fn options(args: &[OsString]) -> impl Iterator<Item = &OsString> {
    args.iter().skip(1).take_while(|a| *a != "--")
}

fn paths_query(top: &Path, first: &Path, second: &Path) -> Result<Query, CmdError> {
    let title = format!("Changes from {} to {}", first.display(), second.display());
    let files = [suffixes::git_path(top, first)?, suffixes::git_path(top, second)?];
    Ok(Query::new(
        &["diff", "--no-index"],
        &title,
        false,
        ("{worktree}", "{worktree}"),
    )
    .with_files(&files))
}

/// Git receives absolute host paths. A visit needs the worktree's connection again.
pub(crate) fn compared_path(top: &Path, path: &Path) -> PathBuf {
    match ned_platform::fs::ssh::RemoteName::parse(top) {
        Some(host) => host.with_path(path).to_path(),
        None => top.join(path),
    }
}

async fn diff_paths(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repo_here(&core, &inv).await?;
    let first = suffixes::read_path(&core, &inv, "First file: ", true, false).await?;
    let second = suffixes::read_path(&core, &inv, "Second file: ", true, false).await?;
    let query = paths_query(&repo.paths().worktree, &first, &second)?;
    show_diff(&core, &inv, &repo, DiffSpec::Query(query))
}

fn change_spec(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    change: impl FnOnce(&mut DiffRequest) -> Result<DiffSpec, CmdError>,
) -> CmdResult {
    let b = inv.buffer;
    let state = state_of(cx.editor(), b).ok_or_else(|| CmdError::user("Not a diff buffer"))?;
    let repo = sections::repo_of(cx.editor(), b).ok_or_else(|| CmdError::user("Not a diff buffer"))?;
    let mut next = state.requested();
    if let Some(call) = ned_core::menu::engine::invoked(inv).filter(|call| &*call.name == DIFF_REFRESH_MENU) {
        next.args = DiffArgs::new(call.args.clone());
    }
    next.spec = change(&mut next)?;
    show_with(cx, &repo, b, &state, next);
    Ok(())
}

fn change_range(cx: &mut Cx<'_>, inv: &Invocation, rewrite: fn(&str) -> String) -> CmdResult {
    change_spec(cx, inv, |next| match &next.spec {
        DiffSpec::Query(query) => query
            .range()
            .map(|range| DiffSpec::Query(range_query(&rewrite(range)).with_files(query.files())))
            .ok_or_else(|| CmdError::user("No range to change")),
        DiffSpec::Unstaged | DiffSpec::Staged => Err(CmdError::user("No range to change")),
    })
}

fn switch_range_type(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_range(cx, inv, switched_range)
}

fn flip_revs(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    change_range(cx, inv, flipped_range)
}

async fn toggle_file_filter(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let state = core
        .read(|r| state_of(r.editor(), inv.buffer))?
        .ok_or_else(|| CmdError::user("Not a diff buffer"))?;
    let mut current = state.requested();
    if let Some(call) = ned_core::menu::engine::invoked(&inv).filter(|call| &*call.name == DIFF_REFRESH_MENU)
    {
        current.args = DiffArgs::new(call.args.clone());
    }
    let limited = match &current.effective() {
        DiffSpec::Query(query) if query.no_index() => return Ok(()),
        DiffSpec::Query(query) => !query.files().is_empty(),
        DiffSpec::Unstaged | DiffSpec::Staged => false,
    };
    let read = if limited || !current.suspended.is_empty() {
        None
    } else {
        let repo = repo_here(&core, &inv).await?;
        let file = crate::pickers::read_tracked_file(&core, &inv, &repo, "Limit to file").await?;
        let mut files = vec![file.to_os_string()];
        let staged = current.spec.query().live == Some(Change::Staged);
        if staged && let Some(orig) = staged_rename_from(&repo, &file, &inv.cancel).await? {
            files.push(orig.to_os_string());
        }
        Some(files)
    };
    core.update(|cx| {
        change_spec(cx, &inv, |next| {
            // Suspend the effective filter, including any files just selected in Refresh.
            let query = next.effective().query();
            next.args.0.truncate(split_files(&next.args.0).0.len());
            let files = match read {
                Some(files) => files,
                None => std::mem::replace(&mut next.suspended, query.files().to_vec()),
            };
            if files.is_empty() {
                match query.live {
                    Some(Change::Staged) => return Ok(DiffSpec::Staged),
                    Some(Change::Unstaged) => return Ok(DiffSpec::Unstaged),
                    _ => {}
                }
            }
            Ok(DiffSpec::Query(query.with_files(&files)))
        })
    })?
}

/// A display toggle only needs a new query if the refresh menu changed the arguments.
pub(crate) fn apply_pending(cx: &mut Cx<'_>, inv: &Invocation, b: BufferId) {
    let Some(call) = crate::menus::git_call(inv).filter(|c| &*c.name == DIFF_REFRESH_MENU) else {
        return;
    };
    // Reusing a lock should only carry over options the user changed in the menu.
    let ed = cx.editor();
    let differs = |buffer| refresh_args(ed, buffer).is_some_and(|a| a.menu() != call.args.as_slice());
    if differs(inv.buffer)
        && (b == inv.buffer || differs(b))
        && let Some(repo) = sections::repo_of(ed, b)
    {
        refresh_buffer(cx, &repo, b, DiffArgs::new(call.args.clone()));
    }
}

fn toggle_refine_hunk(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    apply_pending(cx, inv, inv.buffer);
    toggle_look(cx, inv.buffer, "Hunk refinement", |t| &mut t.refine);
    Ok(())
}

fn toggle_fontify_hunk(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    apply_pending(cx, inv, inv.buffer);
    toggle_look(cx, inv.buffer, "Syntax highlighting", |t| &mut t.fontify);
    Ok(())
}

fn toggle_look(cx: &mut Cx<'_>, b: BufferId, what: &str, which: fn(&mut LookToggles) -> &mut bool) {
    let said = if !diff_look::can_highlight_hunks(cx.editor(), b) {
        format!("{what} is not available here")
    } else if diff_look::diff_text(cx.editor()) == DiffText::Git {
        format!("{what}: none under git.diff_text = \"git\"")
    } else {
        let on = diff_look::toggle(cx, b, which);
        format!("{what} {}", if on { "on" } else { "off" })
    };
    cx.editor().message(said);
}

fn no_file_filter(ctx: &KeyCtx<'_>) -> bool {
    state_of(ctx.editor(), ctx.buffer())
        .is_none_or(|s| matches!(s.requested().spec, DiffSpec::Query(q) if q.no_index()))
}

fn no_range(ctx: &KeyCtx<'_>) -> bool {
    state_of(ctx.editor(), ctx.buffer())
        .is_none_or(|s| !matches!(s.requested().spec, DiffSpec::Query(q) if q.range().is_some()))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_predicate(
        reg,
        "git_no_diff_args",
        Predicate::Key(|ctx| refresh_args(ctx.editor(), ctx.buffer()).is_none()),
    )?;
    define_predicate(
        reg,
        "git_no_hunk_highlighting",
        Predicate::Key(|ctx| !diff_look::can_highlight_hunks(ctx.editor(), ctx.buffer())),
    )?;
    define_predicate(reg, "git_no_file_filter", Predicate::Key(no_file_filter))?;
    define_predicate(reg, "git_no_diff_range", Predicate::Key(no_range))?;
    let git = ned_core::mode::named(reg.editor(), GIT_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the git-page mode is not defined")))?;
    let owner = reg.unit();
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Diff")),
        ..mode_def(DIFF_MODE, git, owner, "A diff in a git buffer.")
    })?;
    for ty in ["file", "hunk", "stat-file"] {
        sections::define_visitor(
            reg,
            ty,
            Rc::new(|core, b, _value, how| Box::pin(visit(core, b, how))),
        );
    }
    let commands: [(&str, StaticPlace, &str, AsyncRun); 14] = [
        (
            "git.diff",
            StaticPlace::Anywhere,
            "Open the diff menu.",
            |core, inv, args| Box::pin(diff_menu(core, inv, args)),
        ),
        (
            "git.diff_refresh",
            StaticPlace::Modes(&["git-page"]),
            "In a Git buffer (`git.status_dwim`), open the menu for diff arguments and hunk display.",
            |core, inv, args| Box::pin(diff_refresh(core, inv, args)),
        ),
        (
            "git.diff_refresh_buffer",
            StaticPlace::Modes(&["git-diff"]),
            "In a diff buffer (`git.diff_dwim`): show its diff with the refresh menu's arguments.",
            |core, inv, _| Box::pin(refresh_with(core, inv, None)),
        ),
        (
            "git.diff_set_defaults",
            StaticPlace::Modes(&["git-diff"]),
            "In a diff buffer (`git.diff_dwim`): show its diff with these arguments and make them the \
             diff menu's for this session.",
            |core, inv, _| Box::pin(refresh_with(core, inv, Some(false))),
        ),
        (
            "git.diff_save_defaults",
            StaticPlace::Modes(&["git-diff"]),
            "In a diff buffer (`git.diff_dwim`): show its diff with these arguments and save them as \
             the diff menu's.",
            |core, inv, _| Box::pin(refresh_with(core, inv, Some(true))),
        ),
        (
            "git.diff_dwim",
            StaticPlace::Anywhere,
            "Show the diff that the section at point suggests.",
            |core, inv, args| Box::pin(diff_dwim(core, inv, args)),
        ),
        (
            "git.diff_unstaged",
            StaticPlace::Anywhere,
            "Show the changes of the work tree that are not staged.",
            |core, inv, args| Box::pin(diff_unstaged(core, inv, args)),
        ),
        (
            "git.diff_staged",
            StaticPlace::Anywhere,
            "Show the staged changes.",
            |core, inv, args| Box::pin(diff_staged(core, inv, args)),
        ),
        (
            "git.diff_worktree",
            StaticPlace::Anywhere,
            "Show the changes of the work tree against HEAD.",
            |core, inv, args| Box::pin(diff_worktree(core, inv, args)),
        ),
        (
            "git.diff_worktree_revision",
            StaticPlace::Anywhere,
            "Show the changes of the work tree against a revision read from the user. The revision defaults \
             to the ref or commit at point.",
            |core, inv, args| Box::pin(diff_worktree_revision(core, inv, args)),
        ),
        (
            "git.diff_range",
            StaticPlace::Anywhere,
            "Show the changes of a range of revisions. The revision defaults to the ref or commit at point.",
            |core, inv, args| Box::pin(diff_range(core, inv, args)),
        ),
        (
            "git.diff_buffer_file",
            StaticPlace::Anywhere,
            "Show the changes of the visited file against HEAD. The file defaults to the file at point.",
            |core, inv, args| Box::pin(diff_buffer_file(core, inv, args)),
        ),
        (
            "git.diff_paths",
            StaticPlace::Anywhere,
            "Show the changes between two files. The file defaults to the file at point.",
            |core, inv, args| Box::pin(diff_paths(core, inv, args)),
        ),
        (
            "git.diff_toggle_file_filter",
            StaticPlace::Modes(&["git-diff"]),
            "In a diff buffer (`git.diff_dwim`): take its file limit off, or give it back. The file defaults \
             to the file at point.",
            |core, inv, args| Box::pin(toggle_file_filter(core, inv, args)),
        ),
    ];
    for (name, place, doc, run) in commands {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))?;
    }
    let sync: [(&str, StaticPlace, &str, SyncRun); 9] = [
        (
            "git.diff_switch_range_type",
            StaticPlace::Modes(&["git-diff"]),
            "In a diff buffer (`git.diff_dwim`): show its range A..B as A...B, or A...B as A..B.",
            switch_range_type,
        ),
        (
            "git.diff_flip_revs",
            StaticPlace::Modes(&["git-diff"]),
            "In a diff buffer (`git.diff_dwim`): show its range A..B the other way round, B..A.",
            flip_revs,
        ),
        (
            "git.diff_toggle_refine_hunk",
            StaticPlace::Modes(diff_look::HIGHLIGHT_MODES),
            "In a diff, status, staging, revision or stash buffer, toggle highlighting of changed words. \
             This requires `git.diff_text` set to `syntax`.",
            toggle_refine_hunk,
        ),
        (
            "git.diff_toggle_fontify_hunk",
            StaticPlace::Modes(diff_look::HIGHLIGHT_MODES),
            "In a diff, status, staging, revision or stash buffer, toggle syntax highlighting in hunks. \
             This requires `git.diff_text` set to `syntax`.",
            toggle_fontify_hunk,
        ),
        (
            "diff.refine_hunk",
            StaticPlace::Modes(&["diff", "git-page"]),
            "In a diff file, or on a hunk in a git buffer (`git.status_dwim`): highlight the words the \
             hunk at point changed.",
            refine_hunk,
        ),
        (
            "diff.hunk_next",
            StaticPlace::Modes(&["diff"]),
            "In a diff file (diff mode): move to the next hunk.",
            hunk_next,
        ),
        (
            "diff.hunk_previous",
            StaticPlace::Modes(&["diff"]),
            "In a diff file (diff mode): move to the previous hunk.",
            hunk_previous,
        ),
        (
            "diff.next_file",
            StaticPlace::Modes(&["git-page"]),
            "In a git buffer (`git.status_dwim`): move to the next file's heading.",
            next_file,
        ),
        (
            "diff.previous_file",
            StaticPlace::Modes(&["git-page"]),
            "In a git buffer (`git.status_dwim`): move to the previous file's heading.",
            previous_file,
        ),
    ];
    for (name, place, doc, run) in sync {
        reg.command(CommandDef::at(place, name, doc, Handler::Sync(run)))?;
    }
    define_symbols_source(reg, Rc::new(GitIndex))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_filter_can_name_a_file_that_looks_like_a_switch() {
        let args = DiffArgs::new(["-C", "--", "--stat", "-M"].map(Arc::from).to_vec());
        assert!(!args.stat());
        let query = args.apply(range_query("a..b"));
        assert_eq!(query.files(), ["--stat", "-M"].map(OsString::from));
        assert_eq!(
            query.args.as_ref(),
            ["diff", "a..b", "-C", "--", "--stat", "-M"].map(OsString::from)
        );
    }

    #[test]
    fn stopped_patch_waits_for_other_groups_and_keeps_any_rows() {
        let empty = Progress {
            done: true,
            succeeded: true,
            ..Progress::default()
        };
        let stopped = Progress {
            done: true,
            cancelled: true,
            ..Progress::default()
        };
        let partial = Progress { files: 1, ..stopped };
        let streaming = Progress {
            files: 1,
            ..Progress::default()
        };
        assert!(matches!(patch_readiness([streaming]), Readiness::Streaming));
        assert!(matches!(
            patch_readiness([partial, Progress::default()]),
            Readiness::Streaming
        ));
        assert!(matches!(patch_readiness([empty]), Readiness::Ready));
        assert!(matches!(patch_readiness([stopped]), Readiness::Cancelled));
        assert!(matches!(patch_readiness([partial]), Readiness::Ready));
        assert!(matches!(
            patch_readiness([stopped, Progress::default()]),
            Readiness::Waiting
        ));
        assert!(matches!(patch_readiness([empty, stopped]), Readiness::Cancelled));
        assert!(matches!(
            patch_readiness([stopped, empty, partial]),
            Readiness::Ready
        ));
    }
}
