// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Directory listings and file lists. Each buffer has one sync task that reads into `DirState`
//! and renders keyed rows so unchanged entries keep their text and point.
//! Watch refreshes wait for name editing to finish.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::{LocalBoxFuture, join_all};
use ned_base::{
    AnchorId, BufferId, CancelToken, FaceId, Generation, ItemKey, KeymapId, ModeId, Pos, Prio, ViewId,
    defer_drop,
};
use ned_complete::session::Matching;
use ned_core::buffer::name::path_title;
use ned_core::buffer::provider::{BufferProvider, Refresh};
use ned_core::buffer::{BufferFlags, BufferKind, BufferProps, BufferSpec, Role, Visibility, kind};
use ned_core::command::args::cancellable;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdFlags, CmdResult, CommandDef, Handler, Invocation, StaticPlace,
};
use ned_core::editor::Affected;
use ned_core::face::{FaceSpec, Weight, palette_face};
use ned_core::files::visit::DirVisitor;
use ned_core::files::visit::moves::MoveVisits;
use ned_core::files::{SizeFlavor, human_readable};
use ned_core::list::{self, Item, ItemFlags, ItemKind, ListBehavior, Visit};
use ned_core::mode::{Detect, ModeDef, ModeKind, activate};
use ned_core::option::opt;
use ned_core::project::ProjectRoot;
use ned_core::project::root::{cached_root, find_root};
use ned_core::prompt::notify::{Notification, notify};
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{CoreSender, TaskScope, services};
use ned_core::section::keyed::keyed_doc;
use ned_core::section::{KeepWindowStarts, KeyedBlock, RenderMode, render_doc_with_mode};
use ned_core::value::{Callback, Value};
use ned_core::view::side::KeepsWindow;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_match::{Pattern, PatternConfig};
use ned_platform::fs::ssh::{Connection, RemoteName};
use ned_platform::time::WindowsTimeZone;
use ned_platform::watch::{ChangeKind, Depth, FsBatch, FsSink, WatchSpec, WatchSub};
use ned_text::{
    CursorRel, DecorKind, DecorScope, Decoration, Gravity, Selection, SelectionSet, Side, SpanProps,
    StyledText,
};
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use smallvec::SmallVec;
use tokio::sync::oneshot;

use crate::browse::collapse;
use crate::browse::narrow::NarrowIndex;
use crate::listing::{self, Entry, Listed, RawDir, RawFiles, Reader, Sort, Tree, owners};
use crate::listing_format::{Line, Now};
use crate::look;
use crate::omit::Omit;
use crate::{preview, session};

pub const DIR_MODE: &str = "dir";

pub const DIR_KIND: &str = kind::DIR_LISTING;

/// Project trees stay out of the directory picker and history.
pub const TREE_KIND: &str = "dir-tree";

pub const FILES_KIND: &str = "file-list";

pub const DIR_MAP: &str = "dir";

/// The key of the header line's block: no file name or path holds a NUL.
pub(crate) const HEADER_KEY: &str = "\0";

const EXPORT_KEY: &str = "\0export";

pub(crate) const WATCH_DEBOUNCE: Duration = Duration::from_millis(200);

/// Bound the delay when changes arrive without a pause.
pub(crate) const WATCH_LATENCY: Duration = Duration::from_secs(1);

pub(crate) const SUBTREE_PREFIX: &str = " │";

#[derive(Clone, Copy, Debug)]
pub(crate) struct Faces {
    header: FaceId,
    directory: FaceId,
    symlink: FaceId,
    broken: FaceId,
    mark: FaceId,
    marked: FaceId,
    flagged: FaceId,
    narrow: [FaceId; 4],
}

impl Faces {
    pub(crate) fn narrow(&self) -> [FaceId; 4] {
        self.narrow
    }

    pub(crate) fn name(&self, entry: &Entry, mark: char) -> Option<FaceId> {
        match mark {
            ' ' if entry.broken => Some(self.broken),
            ' ' if entry.is_link() => Some(self.symlink),
            ' ' if entry.is_dir => Some(self.directory),
            ' ' => None,
            'D' => Some(self.flagged),
            _ => Some(self.marked),
        }
    }
}

/// Column ranges are byte offsets from the start of the entry's line.
#[derive(Debug)]
pub(crate) struct Tag {
    pub entry: Arc<Entry>,
    pub name: Range<usize>,
    pub link: Option<Range<usize>>,
    /// Includes the file type and either Unix permissions or Windows attributes.
    pub mode: Option<Range<usize>>,
    /// The editable part of `mode`, absent on Windows file systems.
    pub perms: Option<Range<usize>>,
    pub size: Option<Range<usize>>,
    pub date: Option<Range<usize>>,
    pub open: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Search {
    pub dirs: Vec<PathBuf>,
    pub query: Arc<str>,
}

#[derive(Clone)]
pub(crate) enum FileSet {
    /// Paths relative to the buffer's directory, or absolute.
    Paths(Arc<Vec<PathBuf>>),
    /// The first listing reads an exported picker's paths on the CPU pool.
    Picker(Arc<Matching>),
}

impl std::fmt::Debug for FileSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileSet::Paths(paths) => f.debug_tuple("Paths").field(&paths.len()).finish(),
            FileSet::Picker(_) => f.write_str("Picker"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Source {
    Dir,
    Files {
        title: Arc<str>,
        files: FileSet,
        search: Option<Search>,
        /// An export's query or the progress of a running search.
        header: Option<Arc<str>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Spot {
    Entry(Arc<str>),
    Result {
        key: Arc<str>,
        from: OpPoint,
    },
    /// On the first file that is not `.` or `..`.
    FirstFile,
    /// Keep following the first sorted result while batches arrive.
    SearchFirst(OpPoint),
}

type SelectionId = (u64, u64);

fn selection_id(sels: &SelectionSet) -> SelectionId {
    (sels.generation(), sels.writes())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpPoint {
    epoch: u64,
    key: Option<Arc<str>>,
    selection: SelectionId,
}

impl OpPoint {
    pub(crate) fn capture(ed: &mut Editor, view: ViewId, buf: BufferId) -> Option<Self> {
        ed.flush(buf);
        let v = ed.views.get(view).filter(|v| v.buffer == buf)?;
        let line = entry_line_at(ed, buf, v.sels.primary().head);
        let d = state(ed, buf)?;
        Some(Self {
            epoch: d.epoch,
            key: line.map(|l| Arc::clone(&l.tag.entry.key)),
            selection: d.before_render(selection_id(&v.sels)),
        })
    }

    fn same_selection(&self, now: &Self) -> bool {
        self.epoch == now.epoch && self.selection == now.selection
    }

    pub(crate) fn stayed(&self, now: &Self, tree: &Tree, moving: bool) -> bool {
        // A watch may have relisted a move already, displacing point from the vanished row.
        self.same_selection(now)
            && (self.key == now.key || moving && self.key.as_ref().is_some_and(|key| tree.get(key).is_none()))
    }
}

#[derive(Clone, Debug)]
enum Relist {
    Full,
    Added(Vec<PathBuf>, CancelToken),
    /// The empty key names the root.
    Directories(Vec<(Arc<str>, PathBuf)>),
    Entries(Vec<Arc<Entry>>),
    Resort,
}

#[derive(Default)]
struct SyncState {
    relist: VecDeque<Relist>,
    wanted: u64,
    rendered: u64,
    /// A prepared render must not overwrite a mark patched into the installed rows.
    rendering: Option<CancelToken>,
    /// Another toggle needs every row until the new marks and items are ready together.
    bulk_marks: bool,
    running: bool,
    handle: Option<ned_core::runtime::TaskHandle>,
    /// A guard must reset only its own task.
    task: u64,
    done: Vec<oneshot::Sender<()>>,
    /// Waiters whose last queued read has started. Later arrivals need the next snapshot.
    reading_for: usize,
    visit: Option<VisitWait>,
}

/// A new visit waits for the first listing or a change of root.
struct VisitWait {
    reply: oneshot::Sender<Result<(), CmdError>>,
    failure: Option<CmdError>,
}

impl SyncState {
    /// Interrupt the old read so the new directory can load immediately.
    fn leave_listing(&mut self) {
        if let Some(visit) = self.visit.take() {
            // Moving on counts as success.
            let _ = visit.reply.send(Ok(()));
        }
        if let Some(task) = self.handle.take() {
            task.cancel();
        }
        if let Some(rendering) = self.rendering.take() {
            rendering.cancel();
        }
        self.running = false;
        self.bulk_marks = false;
        self.done.clear();
        self.reading_for = 0;
        self.relist.clear();
    }

    fn wait(&mut self) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        self.done.push(sender);
        receiver
    }

    fn notify(&mut self, ready: usize) {
        self.reading_for = 0;
        for waiter in self.done.drain(..ready) {
            let _ = waiter.send(());
        }
        if let Some(visit) = self.visit.take() {
            let _ = visit.reply.send(visit.failure.map_or(Ok(()), Err));
        }
    }

    fn want(&mut self, want: Relist) {
        // New search hits join the source only once their metadata has been read.
        // A full refresh sees just the settled paths, so keep pending hits after it.
        if matches!(self.relist.front(), Some(Relist::Full)) && !matches!(want, Relist::Added(..)) {
            return;
        }
        if matches!(want, Relist::Full) {
            self.relist.retain(|read| matches!(read, Relist::Added(..)));
            self.relist.push_front(want);
            return;
        }
        let pending = self
            .relist
            .iter_mut()
            .find(|read| std::mem::discriminant(*read) == std::mem::discriminant(&want));
        match (pending, want) {
            (Some(Relist::Added(paths, _)), Relist::Added(more, _)) => paths.extend(more),
            (Some(Relist::Directories(dirs)), Relist::Directories(more)) => {
                for dir in more {
                    if !dirs.iter().any(|(key, _)| *key == dir.0) {
                        dirs.push(dir);
                    }
                }
            }
            (Some(Relist::Entries(entries)), Relist::Entries(more)) => {
                for entry in more {
                    if !entries.iter().any(|e| e.key == entry.key) {
                        entries.push(entry);
                    }
                }
            }
            (Some(Relist::Resort), Relist::Resort) => {}
            (_, want) => self.relist.push_back(want),
        }
    }
}

type MarkChanges = RefCell<FxHashSet<Arc<str>>>;

pub(crate) struct DirState {
    /// The directory listed, or the one a file list is relative to.
    pub root: PathBuf,
    pub source: Source,
    pub sort: Sort,
    pub details: bool,
    pub side: bool,
    pub omit: Option<Arc<Omit>>,
    pub report_omit: bool,
    pub filter: Option<Arc<str>>,
    /// The one file visited outside the current narrowing.
    pub revealed: Option<Arc<str>>,
    pub subtrees: Vec<(Arc<str>, PathBuf)>,
    /// Reopen these subtrees when the project tree moves back above them.
    parked: Vec<PathBuf>,
    /// Render snapshots share the marks until a command changes them.
    marks: Arc<FxHashMap<Arc<str>, char>>,
    /// A mark followed by an unmark still supersedes an earlier content search.
    mark_changes: Vec<Weak<MarkChanges>>,
    free: Option<u64>,
    free_request: Option<ned_core::runtime::TaskHandle>,
    name_request: Option<ned_core::runtime::TaskHandle>,
    /// Paths a completed operation removed, or put something else at, since their directory was read.
    removed: FxHashSet<PathBuf>,
    /// A read that began before a move must not prune marks at their new names.
    removal_generation: u64,
    subtree_errors: Arc<FxHashMap<Arc<str>, String>>,
    pub tree: Arc<Tree>,
    pub(crate) narrowed: Option<NarrowIndex>,
    sync: SyncState,
    watches: FxHashMap<PathBuf, WatchSub>,
    /// Where point goes in a view once a render of at least this state is in.
    spot: Option<(ViewId, Spot, u64)>,
    /// Selection identities before and after the last uninterrupted series of renders.
    mapped: Vec<(SelectionId, SelectionId)>,
    /// Whether the project lookup for this directory has finished.
    named: bool,
    /// Discard reads begun before the buffer changed directories or restarted a search.
    epoch: u64,
    /// A missing directory counts as deleted only after a successful listing in this epoch.
    listed: Option<u64>,
    counts: Option<Counts>,
}

/// Header counts exclude `.` and `..` and count links to directories as directories.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub files: usize,
    pub dirs: usize,
    pub marked: usize,
    pub flagged: usize,
    omitted: usize,
}

impl Counts {
    fn change_mark(&mut self, old: char, new: char) {
        use crate::marks::{FLAGGED, MARKED};
        self.marked = self.marked.saturating_sub(usize::from(old == MARKED)) + usize::from(new == MARKED);
        self.flagged = self.flagged.saturating_sub(usize::from(old == FLAGGED)) + usize::from(new == FLAGGED);
    }
}

#[derive(Default)]
struct Drawn {
    narrowed: Option<NarrowIndex>,
    counts: Counts,
    heads: Vec<Heads>,
}

struct Heads {
    of: Owner,
    heads: Vec<Head>,
    selection: Option<SelectionId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    View(ViewId),
    /// Selections saved for the next window (`Buffer::last_sels`).
    Buffer,
    /// A point a window remembers in the listing ([`ned_core::view::history::points`]).
    Point(AnchorId),
}

struct Head {
    item: Option<ItemKey>,
    entry: Option<Arc<str>>,
    on_name: bool,
}

impl Drop for DirState {
    fn drop(&mut self) {
        for task in [&self.free_request, &self.name_request, &self.sync.handle]
            .into_iter()
            .flatten()
        {
            task.cancel();
        }
    }
}

impl DirState {
    fn new(root: PathBuf, source: Source) -> Self {
        DirState {
            root,
            source,
            sort: Sort::Name,
            details: true,
            side: false,
            omit: None,
            report_omit: false,
            filter: None,
            revealed: None,
            subtrees: Vec::new(),
            parked: Vec::new(),
            removed: FxHashSet::default(),
            removal_generation: 0,
            subtree_errors: Arc::default(),
            marks: Arc::default(),
            mark_changes: Vec::new(),
            free: None,
            free_request: None,
            name_request: None,
            tree: Arc::new(Tree::default()),
            narrowed: None,
            sync: SyncState::default(),
            watches: FxHashMap::default(),
            spot: None,
            mapped: Vec::new(),
            named: false,
            epoch: 0,
            listed: None,
            counts: None,
        }
    }

    fn before_render(&self, current: SelectionId) -> SelectionId {
        self.mapped
            .iter()
            .find(|(_, end)| *end == current)
            .map_or(current, |(start, _)| *start)
    }

    /// A completed operation may have removed or replaced this entry or an ancestor since the last read.
    pub(crate) fn actionable(&self, entry: &Entry) -> bool {
        (self.removed.is_empty() || !entry.path.ancestors().any(|path| self.removed.contains(path)))
            && self.tree.get(&entry.key).is_some_and(|live| {
                live.path == entry.path && live.is_dir == entry.is_dir && live.same_entry(entry)
            })
    }

    pub fn is_dir_listing(&self) -> bool {
        matches!(self.source, Source::Dir)
    }

    pub fn mark(&self, key: &str) -> Option<char> {
        self.marks.get(key).copied()
    }

    pub(crate) fn counts(&self) -> Option<Counts> {
        self.counts
    }

    pub fn marks(&self) -> &FxHashMap<Arc<str>, char> {
        &self.marks
    }

    pub(crate) fn watch_marks(&mut self) -> Rc<MarkChanges> {
        let changed = Rc::new(MarkChanges::default());
        self.mark_changes.retain(|scan| scan.strong_count() > 0);
        self.mark_changes.push(Rc::downgrade(&changed));
        changed
    }

    pub(crate) fn set_mark(&mut self, key: &Arc<str>, mark: Option<char>) -> bool {
        let old = self.mark(key);
        if old == mark {
            return false;
        }
        for changed in self.mark_changes.iter().filter_map(Weak::upgrade) {
            changed.borrow_mut().insert(Arc::clone(key));
        }
        let marks = Arc::make_mut(&mut self.marks);
        match mark {
            Some(c) => marks.insert(key.clone(), c),
            None => marks.remove(key),
        };
        true
    }

    pub fn clear_marks(&mut self) -> usize {
        let n = self.marks.len();
        if n > 0 {
            for changed in self.mark_changes.iter().filter_map(Weak::upgrade) {
                changed.borrow_mut().extend(self.marks.keys().cloned());
            }
            self.marks = Arc::default();
        }
        n
    }

    pub fn narrowing(&self) -> Option<Pattern> {
        self.filter
            .as_deref()
            .map(|f| Pattern::compile(f, &PatternConfig::default()))
    }

    pub fn has_subtree(&self, key: &str) -> bool {
        self.subtrees.iter().any(|(k, _)| &**k == key)
    }

    fn awaits_listing(&self, tree: &Tree, key: &str) -> bool {
        key.rsplit_once('/')
            .is_some_and(|(parent, _)| self.has_subtree(parent) && !tree.subtrees.contains_key(parent))
    }

    /// Only external replacements need their old marks cleared. Operations handle their own marks.
    fn changed_subtrees(&mut self, tree: &Tree, replaced: &FxHashSet<PathBuf>) -> Vec<Arc<str>> {
        let mut changed = Vec::new();
        let mut elsewhere = Vec::new();
        for (key, dir) in &self.subtrees {
            if dir.ancestors().any(|p| replaced.contains(p)) {
                changed.push(Arc::clone(key));
            } else if let (Some(old), Some(new)) = (self.tree.get(key), tree.get(key))
                && !old.same_entry(new)
            {
                elsewhere.push(Arc::clone(key));
                changed.push(Arc::clone(key));
            }
        }
        self.clear_marks_below(&elsewhere);
        changed
    }

    pub(crate) fn clear_marks_below(&mut self, dirs: &[Arc<str>]) {
        if dirs.is_empty() {
            return;
        }
        let inside = self
            .marks
            .keys()
            .filter(|key| dirs.iter().any(|dir| is_inside(key, dir)));
        for key in inside.cloned().collect::<Vec<_>>() {
            self.set_mark(&key, None);
        }
    }

    /// A queued watch report can outlive a fold or a root move.
    fn directory_key(&self, dir: &Path) -> Option<Arc<str>> {
        if !self.is_dir_listing() {
            return None;
        }
        if self.root == dir {
            return Some(Arc::from(""));
        }
        self.subtrees
            .iter()
            .find(|(_, sub)| sub == dir)
            .map(|(key, _)| key.clone())
    }

    fn listed_dirs<'a>(&self, parents: impl Iterator<Item = &'a Path>) -> Vec<(Arc<str>, PathBuf)> {
        let mut seen = FxHashSet::default();
        parents
            .filter(|dir| seen.insert(*dir))
            .filter_map(|dir| Some((self.directory_key(dir)?, dir.to_owned())))
            .collect()
    }

    pub fn lists(&self, dir: &Path) -> bool {
        if self.is_dir_listing() {
            return self.root == dir || self.subtrees.iter().any(|(_, sub)| sub == dir);
        }
        self.tree.lists_files_in(dir)
    }

    pub fn lists_inside(&self, path: &Path) -> bool {
        if self.is_dir_listing() {
            return false;
        }
        let dirs = &self.tree.dirs;
        // The directories inside `path` sort right after it.
        let at = dirs.partition_point(|d| d.as_path() < path);
        dirs.get(at).is_some_and(|d| d.starts_with(path))
    }
}

fn is_inside(key: &str, dir: &str) -> bool {
    key.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

pub(crate) fn state(ed: &Editor, buf: BufferId) -> Option<&DirState> {
    ed.buffers.get(buf)?.ext.get::<DirState>()
}

pub(crate) fn state_mut(ed: &mut Editor, buf: BufferId) -> Option<&mut DirState> {
    ed.buffers.get_mut(buf)?.ext.get_mut::<DirState>()
}

/// Once the remote home is known, its relative and absolute paths must share a listing.
/// Visits never reuse a project tree.
pub(crate) fn find(ed: &Editor, dir: &Path) -> Option<BufferId> {
    find_listing(ed, dir, false)
}

pub(crate) fn find_listing(ed: &Editor, dir: &Path, side: bool) -> Option<BufferId> {
    let absolute = absolute_on_host(ed, dir);
    let dir = absolute.as_deref().unwrap_or(dir);
    ed.buffers.iter().find_map(|(id, b)| {
        b.ext
            .get::<DirState>()
            .filter(|d| d.is_dir_listing() && d.side == side && d.root == dir)
            .map(|_| id)
    })
}

pub(crate) fn relative_on_host(path: &Path) -> bool {
    RemoteName::parse(path).is_some_and(|name| {
        let path = name.path();
        !path.as_os_str().is_empty() && !ned_platform::path::is_posix_absolute(path)
    })
}

pub(crate) fn absolute_on_host(ed: &Editor, path: &Path) -> Option<PathBuf> {
    if !relative_on_host(path) {
        return None;
    }
    ned_core::files::remote::hosts(ed)?.absolute(path)
}

pub(crate) fn all(ed: &Editor) -> impl Iterator<Item = (BufferId, &DirState)> {
    ed.buffers
        .iter()
        .filter_map(|(id, b)| b.ext.get::<DirState>().map(|d| (id, d)))
}

pub(crate) fn not_listing() -> CmdError {
    CmdError::user("Not a directory listing")
}

/// The dir buffer of the invocation's view and its point, after the flush that maps point.
pub(crate) fn here(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(BufferId, Pos), CmdError> {
    let (buf, at) = list::grammar::point(cx, inv).ok_or_else(not_listing)?;
    state(cx.editor(), buf).ok_or_else(not_listing)?;
    Ok((buf, at))
}

/// Archive listings have no `DirState`, so they keep every tag.
pub(crate) fn tag_of(ed: &Editor, buf: BufferId, key: ItemKey) -> Option<Arc<Tag>> {
    let payload = ed.buffers.get(buf)?.items.get(key)?.payload.clone()?;
    let tag = payload.downcast::<Tag>().ok()?;
    state(ed, buf)
        .is_none_or(|d| d.actionable(&tag.entry))
        .then_some(tag)
}

pub(crate) fn entry_at(ed: &Editor, buf: BufferId, at: Pos) -> Option<(ItemKey, Arc<Tag>)> {
    let key = ed.buffers.get(buf)?.items.at(at)?;
    tag_of(ed, buf, key).map(|tag| (key, tag))
}

pub(crate) fn entries(ed: &Editor, buf: BufferId) -> Vec<(ItemKey, Range<Pos>, Arc<Tag>)> {
    let Some(buffer) = ed.buffers.get(buf) else {
        return Vec::new();
    };
    buffer
        .items
        .iter()
        .filter_map(|(key, range, item)| {
            let tag = item.payload.clone()?.downcast::<Tag>().ok()?;
            state(ed, buf)
                .is_none_or(|d| d.actionable(&tag.entry))
                .then_some((key, range, tag))
        })
        .collect()
}

pub(crate) struct EntryLine {
    pub key: ItemKey,
    pub line: u32,
    pub start: Pos,
    pub tag: Arc<Tag>,
    pub mark: Option<char>,
}

/// One-based, inclusive line range. Seek to the first item to avoid walking the whole listing.
pub(crate) fn entries_on(ed: &Editor, buf: BufferId, first: u32, last: u32) -> Vec<EntryLine> {
    let (Some(buffer), Some(d)) = (ed.buffers.get(buf), state(ed, buf)) else {
        return Vec::new();
    };
    if first > last {
        return Vec::new();
    }
    let text = buffer.text();
    let from = text.line_range(first.saturating_sub(1)).start;
    let to = text.line_range(last.saturating_sub(1)).end;
    let items = &buffer.items;
    let any = |_: ItemKey, _: &Item| true;
    let begin = match from.checked_sub(1) {
        Some(before) => items.next_after(before, any),
        None => items.first(any),
    };
    let Some(begin) = begin else {
        return Vec::new();
    };
    let head = items
        .range(begin)
        .and_then(|range| Some((begin, range, items.get(begin)?)));
    head.into_iter()
        .chain(items.iter_after(begin))
        .take_while(|(_, range, _)| range.start <= to)
        .filter_map(|(key, range, item)| {
            let tag = item.payload.clone()?.downcast::<Tag>().ok()?;
            if !d.actionable(&tag.entry) {
                return None;
            }
            Some(EntryLine {
                key,
                line: text.line_of(range.start) + 1,
                start: range.start,
                mark: d.marks.get(&tag.entry.key).copied(),
                tag,
            })
        })
        .collect()
}

pub(crate) fn entry_line_at(ed: &Editor, buf: BufferId, at: Pos) -> Option<EntryLine> {
    let line = ed.buffers.get(buf)?.text().line_of(at) + 1;
    entries_on(ed, buf, line, line).into_iter().next()
}

fn name_start(ed: &Editor, buf: BufferId, key: ItemKey) -> Option<Pos> {
    let start = ed.buffers.get(buf)?.items.range(key)?.start;
    Some(start + tag_of(ed, buf, key).map_or(0, |t| t.name.start))
}

pub(crate) fn goto_name(ed: &mut Editor, view: ViewId, buf: BufferId, key: ItemKey) {
    let Some(at) = name_start(ed, buf, key) else {
        return;
    };
    if let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == buf) {
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    }
}

fn spot_item(ed: &Editor, buf: BufferId, spot: &Spot) -> Option<ItemKey> {
    ed.buffers.get(buf)?.items.iter().find_map(|(key, _, item)| {
        let tag = item.payload.as_ref()?.downcast_ref::<Tag>()?;
        let hit = match spot {
            Spot::Entry(k) | Spot::Result { key: k, .. } => tag.entry.key == *k,
            Spot::FirstFile | Spot::SearchFirst(_) => !tag.entry.is_dots(),
        };
        hit.then_some(key)
    })
}

pub(crate) fn place(ed: &mut Editor, view: ViewId, buf: BufferId, spot: &Spot) -> bool {
    match spot_item(ed, buf, spot) {
        Some(key) => {
            goto_name(ed, view, buf, key);
            true
        }
        None => false,
    }
}

/// Allow slightly longer than the default `input.gate_ms` before showing the loading state.
const FRAME_HOLD: Duration = Duration::from_millis(250);

/// Hold redisplay so rows, icons, point and header appear together.
pub(crate) fn hold_frame(cx: &mut Cx<'_>, buf: BufferId) {
    if state(cx.editor(), buf).is_some_and(|d| d.sync.running) {
        cx.gate().hold_frame_for(buf, FRAME_HOLD);
    }
}

pub(crate) fn release_frame(cx: &mut Cx<'_>, buf: BufferId) {
    let ed = cx.editor();
    let busy = state(ed, buf).is_some_and(|d| d.sync.running) || collapse::probing(ed, buf);
    if !busy {
        cx.gate().release_frame_for(buf);
    }
}

/// Call before requesting the render. The target version is the next one requested.
pub(crate) fn place_after_render(ed: &mut Editor, view: ViewId, buf: BufferId, spot: Spot) {
    if let Some(d) = state_mut(ed, buf) {
        d.spot = Some((view, spot, d.sync.wanted + 1));
    }
}

pub(crate) fn place_later(cx: &mut Cx<'_>, view: ViewId, buf: BufferId, spot: Spot) {
    let ed = cx.editor();
    if !place(ed, view, buf, &spot)
        && let Some(d) = state_mut(ed, buf)
    {
        d.spot = Some((view, spot, d.sync.rendered + 1));
    }
}

pub(crate) fn create(cx: &mut Cx<'_>, root: PathBuf, source: Source) -> Result<BufferId, CmdError> {
    create_with(cx, root, source, false)
}

pub(crate) fn create_with(
    cx: &mut Cx<'_>,
    root: PathBuf,
    source: Source,
    side: bool,
) -> Result<BufferId, CmdError> {
    let mode = ned_core::mode::named(cx.editor(), DIR_MODE)
        .ok_or_else(|| CmdError::user("The directory listing is not set up"))?;
    let name = match &source {
        Source::Dir => cached_listing_title(cx.editor(), &root, side),
        Source::Files { title, .. } => title.to_string(),
    };
    let listing = matches!(source, Source::Dir).then(|| root.clone());
    let kind = match (&listing, side) {
        (Some(_), true) => TREE_KIND,
        (Some(_), false) => DIR_KIND,
        (None, _) => FILES_KIND,
    };
    let mut props = BufferProps::new(Role::Tool, kind);
    if side {
        props.visibility = Some(Visibility::Hidden);
    }
    let ed = cx.editor();
    let loading = match &source {
        Source::Files {
            header: Some(header), ..
        } => format!("{header}\n"),
        Source::Dir => format!("{}\n", loading_directory(&root)),
        Source::Files { .. } => String::new(),
    };
    let buf = ed.create_buffer(
        BufferSpec::new(&name, BufferKind::Special)
            .with_props(props)
            .with_text(ned_text::Text::from(loading.as_str()))
            .in_dir(root.clone())
            .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS),
    );
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.provider = Some(Rc::new(ListingProvider));
        let mut d = DirState::new(root, source);
        d.side = side;
        d.details = !side;
        b.ext.insert(d);
        // A sort or a refresh moves lines about: a window keeps its first line's number through them.
        b.ext.insert(KeepWindowStarts);
        if side {
            b.ext.insert(KeepsWindow);
            b.ext.insert(ned_core::view::side::Section::Files);
        }
    }
    if let Some(path) = &listing {
        ed.buffers.name_from_path(buf, &name, path);
    }
    activate::set_major(cx, buf, mode).map_err(|e| CmdError::user(e.to_string()))?;
    rewatch(cx, buf);
    relist(cx.editor(), buf);
    kick(cx, buf);
    if let Some(dir) = listing.as_ref().filter(|_| !side) {
        session::stand_in(cx.editor(), buf, dir);
    }
    Ok(buf)
}

fn cached_listing_title(ed: &Editor, dir: &Path, side: bool) -> String {
    listing_title(dir, cached_root(ed, dir).flatten().as_ref(), side)
}

fn listing_title(dir: &Path, project: Option<&ProjectRoot>, side: bool) -> String {
    let name = buffer_name(dir, project.map(|p| (p.dir.as_path(), &*p.name)));
    if side { format!("tree: {name}") } else { name }
}

fn buffer_of(cx: &mut Cx<'_>, dir: &Path) -> Result<BufferId, CmdError> {
    match find(cx.editor(), dir) {
        Some(buf) => {
            ned_core::project::root::revisit(cx, buf);
            Ok(buf)
        }
        None => create(cx, dir.to_path_buf(), Source::Dir),
    }
}

pub(crate) fn open(cx: &mut Cx<'_>, dir: PathBuf, how: Visit, spot: Spot) -> Result<BufferId, CmdError> {
    let buf = buffer_of(cx, &dir)?;
    session::visited(cx, buf, &dir);
    let view = list::target::show(cx, buf, how)?;
    place_later(cx, view, buf, spot);
    hold_frame(cx, buf);
    Ok(buf)
}

/// A cached directory may predate Save As, or its filter may hide the current file.
pub(crate) async fn open_at_file(core: &AsyncCx, inv: &Invocation, dir: PathBuf, key: Arc<str>) -> CmdResult {
    let spot = Spot::Entry(Arc::clone(&key));
    let waiting = core.update(|cx| {
        let buf = open(cx, dir, Visit::Here, spot.clone())?;
        let ed = cx.editor();
        let file = ed.buffers.get(inv.buffer).and_then(|b| b.file.as_ref());
        if file.is_none_or(|f| f.stat.is_none() && f.saved_hash.is_none())
            || list::editable::is_editing(ed, buf)
        {
            return Ok(None);
        }
        let d = state_mut(ed, buf).ok_or_else(not_listing)?;
        let Some(&(view, _, _)) = d.spot.as_ref().filter(|(_, pending, _)| *pending == spot) else {
            if d.revealed.as_ref().is_some_and(|old| *old != key) {
                d.revealed = None;
                rerender(cx, buf);
            }
            return Ok(None);
        };
        let entry = d.tree.get(&key);
        let refresh = (d.listed.is_some() && entry.is_none_or(|e| !d.actionable(e))).then(|| d.root.clone());
        let reveal = d
            .narrowing()
            .is_some_and(|p| !p.is_match(entry.map_or(&*key, |e| &e.ls.name)));
        d.revealed = reveal.then_some(key);
        if let Some(root) = refresh {
            list_subtree(cx, buf, Arc::from(""), root);
        } else if reveal {
            rerender(cx, buf);
        }
        hold_frame(cx, buf);
        Ok::<_, CmdError>(Some((buf, view)))
    })??;
    if let Some((buf, view)) = waiting {
        wait_for_rows(core, inv, buf, view, |ed| place(ed, view, buf, &spot)).await?;
    }
    Ok(())
}

/// Let commands that need the new row wait for this listing to finish.
pub(crate) async fn wait_for_rows(
    core: &AsyncCx,
    inv: &Invocation,
    buf: BufferId,
    view: ViewId,
    ready: impl FnOnce(&mut Editor) -> bool,
) -> CmdResult {
    let Some(wait) = core.update(|cx| {
        let ed = cx.editor();
        // Editing defers redraw until the user finishes the edit.
        if list::editable::is_editing(ed, buf) {
            return None;
        }
        let d = state_mut(ed, buf).filter(|d| d.sync.running)?;
        Some(d.sync.wait())
    })?
    else {
        return Ok(());
    };
    list::grammar::read_rows(core, inv, view, buf, wait, ready).await
}

/// Even with reuse enabled, leave shared listings and active name edits in place.
pub(crate) fn navigate(cx: &mut Cx<'_>, view: ViewId, buf: BufferId, dir: PathBuf, spot: Spot) -> CmdResult {
    let ed = cx.editor();
    if state(ed, buf).is_some_and(|d| d.side) {
        return crate::side::move_to(cx, view, buf, dir, crate::side::Destination::Place(spot));
    }
    let reuse = opt(ed, REUSE_BUFFER, buf, view) && !list::editable::is_editing(ed, buf);
    let shared = ed.views.iter().filter(|(_, v)| v.buffer == buf).count() > 1;
    if let Some(other) = find(ed, &dir).filter(|&b| b != buf) {
        session::visited(cx, other, &dir);
        let ed = cx.editor();
        ed.show_buffer(view, other);
        if reuse && ed.view_showing(buf).is_none() {
            ed.kill_buffer(buf);
        }
        place_later(cx, view, other, spot);
        hold_frame(cx, other);
        return Ok(());
    }
    if shared || !reuse {
        let other = create(cx, dir.clone(), Source::Dir)?;
        session::visited(cx, other, &dir);
        cx.editor().show_buffer(view, other);
        place_later(cx, view, other, spot);
        hold_frame(cx, other);
        return Ok(());
    }
    session::visited(cx, buf, &dir);
    move_listing(cx, buf, &dir, Vec::new(), Vec::new());
    session::stand_in(cx.editor(), buf, &dir);
    place_after_render(cx.editor(), view, buf, spot);
    hold_frame(cx, buf);
    Ok(())
}

fn move_listing(
    cx: &mut Cx<'_>,
    buf: BufferId,
    dir: &Path,
    subtrees: Vec<(Arc<str>, PathBuf)>,
    parked: Vec<PathBuf>,
) {
    let Some(b) = cx.editor().buffers.get_mut(buf) else {
        return;
    };
    b.dir = dir.to_path_buf();
    if let Some(d) = b.ext.get_mut::<DirState>() {
        d.sync.leave_listing();
        let mut fresh = DirState::new(dir.to_path_buf(), Source::Dir);
        fresh.sort = d.sort;
        fresh.details = d.details;
        fresh.side = d.side;
        fresh.omit = d.omit.clone();
        fresh.subtrees = subtrees;
        fresh.parked = parked;
        fresh.sync = std::mem::take(&mut d.sync);
        fresh.epoch = d.epoch + 1;
        defer_drop(std::mem::replace(&mut d.tree, Arc::new(Tree::default())));
        let side = fresh.side;
        *d = fresh;
        b.props.kind = Arc::from(if side { TREE_KIND } else { DIR_KIND });
        let title = cached_listing_title(cx.editor(), dir, side);
        cx.editor().buffers.name_from_path(buf, &title, dir);
    }
    show_loading(cx, buf, &loading_directory(dir));
    rewatch(cx, buf);
    relist(cx.editor(), buf);
    kick(cx, buf);
}

fn loading_directory(dir: &Path) -> String {
    format!(
        "{}\nReading directory…  Kill this buffer to stop.",
        header_of(dir)
    )
}

fn show_loading(cx: &mut Cx<'_>, buf: BufferId, text: &str) {
    use ned_core::section::render_inline;
    let _ = render_inline(cx, buf, keyed_doc(&[KeyedBlock::new("header", text)]));
    refresh_header(cx.editor(), buf);
}

/// When moving up, keep the old root and its ancestors expanded so the tree stays open.
pub(crate) fn reroot(cx: &mut Cx<'_>, view: Option<ViewId>, buf: BufferId, dir: PathBuf, spot: Spot) {
    reroot_opening(cx, view, buf, dir, &[], spot);
}

pub(crate) fn reroot_opening(
    cx: &mut Cx<'_>,
    view: Option<ViewId>,
    buf: BufferId,
    dir: PathBuf,
    also: &[&Path],
    spot: Spot,
) {
    let Some(d) = state(cx.editor(), buf) else {
        return;
    };
    // Give current expansions priority over older ones when the parked list fills.
    let held: Vec<&Path> = d
        .subtrees
        .iter()
        .map(|(_, path)| path.as_path())
        .chain(std::iter::once(d.root.as_path()))
        .chain(d.parked.iter().map(PathBuf::as_path))
        .collect();
    let parked = parked_out(&dir, &held);
    let open: Vec<&Path> = held.into_iter().chain(also.iter().copied()).collect();
    let subtrees = kept_open(&dir, &open);
    move_listing(cx, buf, &dir, subtrees, parked);
    if let Some(view) = view {
        place_after_render(cx.editor(), view, buf, spot);
    }
    hold_frame(cx, buf);
}

const PARKED: usize = 256;

fn parked_out(dir: &Path, open: &[&Path]) -> Vec<PathBuf> {
    let mut parked: Vec<PathBuf> = Vec::new();
    for path in open {
        if parked.len() == PARKED {
            break;
        }
        if ned_platform::path::below(path, dir).is_none() && !parked.iter().any(|p| p == path) {
            parked.push(path.to_path_buf());
        }
    }
    parked
}

/// Include ancestors first and compare paths using the file system's case rules.
pub(crate) fn kept_open(dir: &Path, open: &[&Path]) -> Vec<(Arc<str>, PathBuf)> {
    let mut kept: Vec<PathBuf> = Vec::new();
    for path in open {
        let Some(rel) = ned_platform::path::below(path, dir) else {
            continue;
        };
        let mut at = PathBuf::new();
        for component in rel.components() {
            at.push(component);
            if !kept.contains(&at) {
                kept.push(at.clone());
            }
        }
    }
    kept.sort();
    kept.into_iter()
        .map(|rel| (Arc::from(listing::key_of_rel(&rel)), dir.join(rel)))
        .collect()
}

pub(crate) fn retarget(cx: &mut Cx<'_>, buf: BufferId, root: PathBuf, source: Source) {
    let Some(b) = cx.editor().buffers.get_mut(buf) else {
        return;
    };
    b.dir.clone_from(&root);
    if let Some(d) = b.ext.get_mut::<DirState>() {
        d.sync.leave_listing();
        d.root = root;
        d.free = None;
        d.counts = None;
        d.source = source;
        defer_drop(std::mem::take(&mut d.tree));
        d.clear_marks();
        d.subtrees.clear();
        d.removed.clear();
        d.filter = None;
        d.revealed = None;
        d.epoch += 1;
    }
    if let Some(Source::Files {
        header: Some(header),
        title,
        ..
    }) = state(cx.editor(), buf).map(|d| &d.source)
    {
        let (header, title) = (header.clone(), title.clone());
        cx.editor().buffers.rename_derived(buf, &title);
        show_loading(cx, buf, &header);
    }
    rewatch(cx, buf);
    relist(cx.editor(), buf);
    kick(cx, buf);
}

pub(crate) fn buffer_name(dir: &Path, project: Option<(&Path, &str)>) -> String {
    match project.and_then(|(root, name)| ned_platform::path::below(dir, root).map(|rel| (name, rel))) {
        Some((name, rel)) if rel.as_os_str().is_empty() => format!("{name}/"),
        Some((name, rel)) => format!("{name}/{}/", ned_platform::path::shown(&rel)),
        None => ned_core::files::visit::abbreviate_dir(dir),
    }
}

fn header_of(root: &Path) -> String {
    format!("  {}:", ned_platform::path::shown(root))
}

pub(crate) fn expand(dir: &Path, typed: &str) -> PathBuf {
    let path = ned_core::files::visit::resolve_path(dir, Path::new(typed));
    ned_core::project::root::normalize(&path)
}

pub(crate) fn relist(ed: &mut Editor, buf: BufferId) -> Option<oneshot::Receiver<()>> {
    let d = state_mut(ed, buf)?;
    d.sync.want(Relist::Full);
    Some(d.sync.wait())
}

pub(crate) enum SearchProgress {
    Searching(Vec<String>, CancelToken),
    Stopped,
    Finished,
}

/// Wait for the listing to catch up before sending the next search batch.
pub(crate) fn add_search_files(
    cx: &mut Cx<'_>,
    buf: BufferId,
    progress: SearchProgress,
) -> Option<oneshot::Receiver<()>> {
    let d = state_mut(cx.editor(), buf)?;
    let Source::Files {
        files: FileSet::Paths(all),
        header,
        ..
    } = &mut d.source
    else {
        return None;
    };
    match progress {
        SearchProgress::Searching(paths, cancel) => {
            d.sync.want(Relist::Added(
                paths.into_iter().map(PathBuf::from).collect(),
                cancel,
            ));
        }
        SearchProgress::Stopped => {
            // Reading's generation check protects a newer search. Keep unrelated refreshes.
            d.sync.relist.retain(|read| !matches!(read, Relist::Added(..)));
            if let Some(rendering) = d.sync.rendering.take() {
                rendering.cancel();
            }
            d.spot
                .take_if(|(_, spot, _)| matches!(spot, Spot::SearchFirst(_) | Spot::FirstFile));
            *header = Some(Arc::from(format!("Search stopped.  {} files found", all.len())));
            d.sync.wanted += 1;
        }
        SearchProgress::Finished => {
            *header = None;
            d.sync.wanted += 1;
        }
    }
    let wait = d.sync.wait();
    kick(cx, buf);
    Some(wait)
}

pub(crate) fn list_subtree(cx: &mut Cx<'_>, buf: BufferId, key: Arc<str>, dir: PathBuf) {
    list_subtrees(cx, buf, vec![(key, dir)]);
}

pub(crate) fn list_subtrees(cx: &mut Cx<'_>, buf: BufferId, subtrees: Vec<(Arc<str>, PathBuf)>) {
    if let Some(d) = state_mut(cx.editor(), buf) {
        d.sync.want(Relist::Directories(subtrees));
    }
    kick(cx, buf);
}

pub(crate) fn resort(cx: &mut Cx<'_>, buf: BufferId) {
    if let Some(d) = state_mut(cx.editor(), buf) {
        d.sync.want(Relist::Resort);
    }
    kick(cx, buf);
}

pub(crate) fn rerender(cx: &mut Cx<'_>, buf: BufferId) {
    if let Some(d) = state_mut(cx.editor(), buf) {
        d.sync.wanted += 1;
    }
    kick(cx, buf);
}

/// A wider marker shifts the name offsets stored in each item and requires a new layout.
pub(crate) fn draw_marks(cx: &mut Cx<'_>, buf: BufferId, changed: Affected<ItemKey>) -> Result<(), CmdError> {
    use ned_core::edit::{Caps, Origin};
    use ned_text::{SpanKeys, SpanPatch};
    let ed = cx.editor();
    ed.flush(buf);
    let d = state_mut(ed, buf).ok_or_else(not_listing)?;
    if let Some(cancel) = d.sync.rendering.take() {
        cancel.cancel();
        d.sync.wanted += 1;
    }
    if changed.is_empty() {
        look::refresh(ed, buf);
        return Ok(());
    }
    let Affected::Keys(keys) = changed else {
        rerender(cx, buf);
        return Ok(());
    };
    if list::editable::is_editing(ed, buf) {
        rerender(cx, buf);
        return Ok(());
    }
    let d = state(ed, buf).ok_or_else(not_listing)?;
    let faces = *ed.ext.get::<Faces>().ok_or_else(not_listing)?;
    let buffer = ed.buffers.get(buf).ok_or_else(not_listing)?;
    // For large, dense changes build all the rows on the pool instead of editing each marker.
    if keys.len() >= 512 && keys.len() >= buffer.items.len() / 2 {
        state_mut(ed, buf).ok_or_else(not_listing)?.sync.bulk_marks = true;
        rerender(cx, buf);
        return Ok(());
    }
    let mut lines = Vec::with_capacity(keys.len());
    let mut counts = d.counts;
    for key in keys {
        let Some(range) = buffer.items.range(key) else {
            continue;
        };
        let Some(tag) = tag_of(ed, buf, key) else { continue };
        let marker = d.mark(&tag.entry.key).unwrap_or(' ');
        let old = buffer.text().chunks(range.clone()).find_map(|s| s.chars().next());
        if old == Some(marker) {
            continue;
        }
        if old.map(char::len_utf8) != Some(marker.len_utf8()) {
            rerender(cx, buf);
            return Ok(());
        }
        if let Some(counts) = &mut counts {
            counts.change_mark(old.unwrap_or(' '), marker);
        }
        lines.push((key, range, tag, marker));
    }
    let err = |e: ned_core::edit::EditError| CmdError::user(e.to_string());
    let mut tx = cx
        .edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(err)?;
    for (_, range, tag, marker) in &lines {
        let at = range.start;
        let cell = at..at + marker.len_utf8();
        tx.replace(cell.clone(), &marker.to_string()).map_err(err)?;
        for (range, face) in [
            (cell, (*marker != ' ').then_some(faces.mark)),
            (
                at + tag.name.start..at + tag.name.end,
                faces.name(&tag.entry, *marker),
            ),
        ] {
            tx.set_span(
                range,
                SpanPatch {
                    keys: SpanKeys::FACE,
                    props: SpanProps {
                        face,
                        ..SpanProps::default()
                    },
                },
            )
            .map_err(err)?;
        }
    }
    ned_core::edit::commit::commit_buffer(cx, buf);
    let ed = cx.editor();
    state_mut(ed, buf).ok_or_else(not_listing)?.counts = counts;
    let buffer = ed.buffers.get_mut(buf).ok_or_else(not_listing)?;
    let version = buffer.version();
    let mut directories = Vec::new();
    for (key, range, tag, _) in lines {
        if tag.entry.is_dir {
            directories.push(buffer.text().line_of(range.start) + 1);
        }
        buffer.items.set_range(key, range);
    }
    for line in directories {
        let entry = entries_on(ed, buf, line, line);
        collapse::decorate(ed, buf, &entry);
    }
    if let Some(index) = state_mut(ed, buf).and_then(|d| d.narrowed.as_mut()) {
        index.version = Some(version);
    }
    look::refresh(ed, buf);
    Ok(())
}

pub(crate) fn kick(cx: &mut Cx<'_>, buf: BufferId) {
    let sender = cx.services().core.clone();
    let Some(d) = state_mut(cx.editor(), buf) else {
        return;
    };
    if d.sync.running {
        return;
    }
    d.sync.running = true;
    d.sync.task += 1;
    let guard = SyncGuard {
        sender,
        buf,
        task: d.sync.task,
        armed: true,
    };
    let task = cx.spawn(TaskScope::Detached, "dir.sync", move |core| {
        Box::pin(sync(core, buf, guard))
    });
    if let Some(d) = state_mut(cx.editor(), buf) {
        d.sync.handle = Some(task);
    }
}

/// Reset on panic or the buffer would never list or render again.
struct SyncGuard {
    sender: CoreSender,
    buf: BufferId,
    task: u64,
    armed: bool,
}

impl Drop for SyncGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (buf, task) = (self.buf, self.task);
        self.sender.apply("dir.sync.reset", move |cx| {
            let Some(d) = state_mut(cx.editor(), buf).filter(|d| d.sync.running && d.sync.task == task)
            else {
                return;
            };
            d.sync.running = false;
            d.sync.rendering = None;
            // Dropping the senders tells waiters the refresh failed.
            d.sync.done.clear();
            d.sync.reading_for = 0;
            d.sync.visit = None;
        });
    }
}

enum Step {
    List(ListSpec),
    Render(RenderSpec),
}

struct ListSpec {
    cancel: CancelToken,
    what: Relist,
    removal_generation: u64,
    epoch: u64,
    root: PathBuf,
    source: Source,
    sort: Sort,
    dots: bool,
    subtrees: Vec<(Arc<str>, PathBuf)>,
    tree: Arc<Tree>,
    reader: Reader,
}

enum Listing {
    Full {
        tree: Tree,
        paths: Option<Arc<Vec<PathBuf>>>,
        file_error: Option<String>,
        errors: Vec<(Arc<str>, String)>,
    },
    Added(Tree, Option<String>),
    Subtrees(Vec<(Arc<str>, Listed)>, Vec<(Arc<str>, String)>),
    Resorted(Tree),
    Renewed(Tree),
    /// An entry disappeared between its watch report and its metadata read.
    MissingEntries,
    /// Only a first listing reports `ENOENT` as an error.
    Gone(CmdError),
}

struct RenderSpec {
    cancel: CancelToken,
    version: u64,
    bulk_marks: bool,
    /// A newer refresh supersedes this render even within the same directory.
    generation: Option<Generation>,
    shown: Shown,
}

struct Shown {
    subtree_errors: Arc<FxHashMap<Arc<str>, String>>,
    tree: Arc<Tree>,
    marks: Arc<FxHashMap<Arc<str>, char>>,
    details: bool,
    omit: Option<Arc<Omit>>,
    filter: Option<Arc<str>>,
    revealed: Option<Arc<str>>,
    header: String,
    export: Option<Arc<str>>,
    faces: Faces,
}

impl Shown {
    fn of(d: &DirState, faces: Faces) -> Shown {
        Shown {
            subtree_errors: Arc::clone(&d.subtree_errors),
            tree: Arc::clone(&d.tree),
            marks: Arc::clone(&d.marks),
            details: d.details,
            omit: d.omit.clone(),
            filter: d.filter.clone(),
            revealed: d.revealed.clone(),
            header: header_of(&d.root),
            export: match &d.source {
                Source::Files { header, .. } => header.clone(),
                Source::Dir => None,
            },
            faces,
        }
    }
}

async fn sync(core: AsyncCx, buf: BufferId, mut guard: SyncGuard) {
    let mut step = core.update(|cx| next_step(cx, buf)).ok().flatten();
    while let Some(next) = step {
        step = match next {
            Step::List(spec) => {
                // Search metadata may block independently of its producer. Drop that read
                // with its provider, without aborting the directory's other queued work.
                let listed = match &spec.what {
                    Relist::Added(_, cancel) => cancellable(cancel, list(&spec))
                        .await
                        .ok()
                        .filter(|_| !cancel.is_cancelled()),
                    _ => Some(list(&spec).await),
                };
                core.update(|cx| {
                    if let Some(listed) = listed {
                        install_listing(cx, buf, spec, listed);
                    }
                    next_step(cx, buf)
                })
            }
            Step::Render(spec) => {
                let version = spec.version;
                let drawn = render(&core, buf, spec).await;
                core.update(|cx| {
                    rendered(cx, buf, version, drawn);
                    next_step(cx, buf)
                })
            }
        }
        .ok()
        .flatten();
    }
    // `next_step` reset the task unless the core itself shut down.
    guard.armed = false;
}

fn next_step(cx: &mut Cx<'_>, buf: BufferId) -> Option<Step> {
    let reader = Reader {
        vfs: cx.services().vfs.clone(),
        cpu: cx.services().cpu.clone(),
    };
    let ed = cx.editor();
    let faces = ed.ext.get::<Faces>().copied();
    let editing = list::editable::is_editing(ed, buf);
    let generation = list::provider::current(ed, buf);
    let dots = opt(ed, DOT_ENTRIES, buf, ViewId::default());
    let d = state_mut(ed, buf)?;
    // Draw a settled snapshot before another refresh, including the stopped search
    // header. Let the first batch of search hits join an empty listing before drawing.
    let show_progress = matches!(d.source, Source::Files { search: Some(_), .. })
        && !matches!(d.sync.relist.front(), Some(Relist::Added(..)));
    if let Some(faces) = faces
        && d.sync.rendered < d.sync.wanted
        && !editing
        && (d.sync.relist.is_empty()
            || (d.is_dir_listing() || show_progress) && d.listed == Some(d.epoch) && d.removed.is_empty())
    {
        let cancel = CancelToken::detached();
        d.sync.rendering = Some(cancel.clone());
        return Some(Step::Render(RenderSpec {
            cancel,
            version: d.sync.wanted,
            bulk_marks: d.sync.bulk_marks,
            generation,
            shown: Shown::of(d, faces),
        }));
    }
    if let Some(what) = d.sync.relist.pop_front() {
        if d.sync.relist.is_empty() {
            d.sync.reading_for = d.sync.done.len();
        }
        let full = matches!(what, Relist::Full);
        let name = full && d.is_dir_listing() && !d.named && d.name_request.is_none();
        let spec = ListSpec {
            cancel: d
                .sync
                .handle
                .as_ref()
                .map_or_else(CancelToken::detached, |task| task.token().clone()),
            removal_generation: d.removal_generation,
            epoch: d.epoch,
            root: d.root.clone(),
            source: d.source.clone(),
            sort: d.sort,
            dots,
            subtrees: if full {
                d.subtrees.clone()
            } else if let Relist::Directories(dirs) = &what {
                dirs.iter().filter(|(k, _)| !k.is_empty()).cloned().collect()
            } else {
                Vec::new()
            },
            tree: Arc::clone(&d.tree),
            reader,
            what,
        };
        if full {
            if d.is_dir_listing() {
                ned_core::redisplay::modeline::set_running_process(
                    cx.editor(),
                    buf,
                    vec![ned_core::redisplay::modeline::Span::new("Directory", &[])],
                );
            }
            if name {
                let root = spec.root.clone();
                let conn = RemoteName::parse(&root).and_then(|name| {
                    ned_core::files::remote::hosts(cx.editor()).map(|hosts| hosts.connection(&name))
                });
                let task = cx.spawn(TaskScope::Detached, "dir.name", move |core| {
                    Box::pin(async move { name_buffer(&core, buf, &root, conn.as_deref()).await })
                });
                if let Some(d) = state_mut(cx.editor(), buf) {
                    d.name_request = Some(task);
                }
            }
            read_free_space(cx, buf);
        }
        return Some(Step::List(spec));
    }
    d.sync.running = false;
    if editing && d.sync.rendered < d.sync.wanted {
        refresh_from_watch(cx, buf);
    } else {
        d.sync.notify(d.sync.done.len());
    }
    release_frame(cx, buf);
    None
}

/// The list provider defers watch refreshes until name editing ends.
fn refresh_from_watch(cx: &mut Cx<'_>, buf: BufferId) {
    cx.spawn(TaskScope::Detached, "dir.watch_refresh", move |core| {
        Box::pin(async move {
            if let Err(err) = list::provider::refresh(&core, buf, Refresh::Watch).await {
                tracing::debug!(target: "ned_dir", "a watched refresh failed: {err}");
            }
        })
    });
}

async fn name_buffer(core: &AsyncCx, buf: BufferId, root: &Path, conn: Option<&Connection>) {
    let lookup = find_root(core, root);
    let project = match conn {
        Some(conn) => conn.until_cleanup(lookup).await,
        None => Some(lookup.await),
    };
    let _ = core.update(|cx| {
        // A delete in the listing raises its epoch. Only another root makes the name stale.
        let Some(d) = state_mut(cx.editor(), buf).filter(|d| d.root == root) else {
            return;
        };
        d.name_request = None;
        if let Some(Ok(project)) = project {
            ned_core::project::root::track(cx, buf);
            name_listing(cx.editor(), buf, root, project.as_ref());
        }
    });
}

pub(crate) fn name_listing(ed: &mut Editor, buf: BufferId, root: &Path, project: Option<&ProjectRoot>) {
    let Some(d) = state_mut(ed, buf).filter(|d| d.is_dir_listing() && d.root == root) else {
        return;
    };
    d.named = true;
    let name = listing_title(root, project, d.side);
    if ed
        .buffers
        .get(buf)
        .and_then(path_title)
        .is_some_and(|base| base != name)
    {
        ed.buffers.name_from_path(buf, &name, root);
    }
}

enum Read {
    Dir(Box<RawDir>),
    Files(RawFiles),
}

async fn list(spec: &ListSpec) -> Result<Listing, CmdError> {
    let reader = &spec.reader;
    let sort = spec.sort;
    match &spec.what {
        Relist::Full => list_all(spec).await,
        Relist::Added(paths, cancel) => {
            let raw = reader
                .read_files(&spec.root, Arc::new(paths.clone()), None)
                .await
                .map_err(|e| CmdError::user(e.to_string()))?;
            let zone = services::local_zone(&reader.cpu).await;
            let (mut raw, owners) = with_owners(reader, raw, RawFiles::ids).await?;
            let tree = spec.tree.clone();
            reader
                .cpu
                .run(Prio::Background, cancel.clone(), move |_| {
                    let windows_zone = WindowsTimeZone::local();
                    let now = Now {
                        now: listing::now(),
                        zone,
                        windows_zone: windows_zone.as_ref(),
                    };
                    let mut dirs = tree.dirs.to_vec();
                    let error = raw.error.take();
                    dirs.extend(raw.take_dirs());
                    dirs.sort_unstable();
                    dirs.dedup();
                    let mut entries: Vec<_> = tree.root.entries.iter().map(|(e, _)| (**e).clone()).collect();
                    entries.extend(
                        raw.into_entries(&owners)
                            .into_iter()
                            .filter(|e| tree.root.get(&e.key).is_none()),
                    );
                    Listing::Added(
                        Tree {
                            root: Arc::new(Listed::new(entries, sort, now)),
                            dirs: dirs.into(),
                            subtrees: tree.subtrees.clone(),
                        },
                        error,
                    )
                })
                .await
                .map_err(|_| CmdError::Cancelled)
        }
        Relist::Directories(dirs) if dirs.iter().any(|(key, _)| key.is_empty()) => list_all(spec).await,
        Relist::Directories(_) => {
            let (raw, errors) = read_subtrees(reader, &spec.subtrees).await;
            let zone = services::local_zone(&reader.cpu).await;
            let (raw, owners) = with_owners(reader, raw, |raw, ids| {
                for (_, dir) in raw {
                    dir.ids(ids);
                }
            })
            .await?;
            let now = listing::now();
            reader
                .cpu
                .run(Prio::Background, CancelToken::detached(), move |_| {
                    let windows_zone = WindowsTimeZone::local();
                    let now = Now {
                        now,
                        zone,
                        windows_zone: windows_zone.as_ref(),
                    };
                    let listed = raw
                        .into_iter()
                        .map(|(key, raw)| (key, Listed::new(raw.into_entries(&owners), sort, now)))
                        .collect();
                    Listing::Subtrees(listed, errors)
                })
                .await
                .map_err(|_| CmdError::Cancelled)
        }
        Relist::Entries(old) => list_entries(spec, old.clone()).await,
        Relist::Resort => {
            let tree = Arc::clone(&spec.tree);
            reader
                .cpu
                .run(Prio::Background, CancelToken::detached(), move |_| {
                    Listing::Resorted(tree.resorted(sort))
                })
                .await
                .map_err(|_| CmdError::Cancelled)
        }
    }
}

async fn with_owners<T: Send + 'static>(
    reader: &Reader,
    read: T,
    ids: fn(&T, &mut owners::HostIds),
) -> Result<(T, owners::HostOwners), CmdError> {
    let (read, found) = reader
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            let mut found = owners::HostIds::default();
            ids(&read, &mut found);
            (read, found)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?;
    Ok((read, found.resolve(&reader.cpu, &*reader.vfs).await))
}

async fn list_entries(spec: &ListSpec, old: Vec<Arc<Entry>>) -> Result<Listing, CmdError> {
    let reader = &spec.reader;
    let zone = services::local_zone(&reader.cpu).await;
    let Some(raw) = reader.read_entries(old).await else {
        // A missing entry means the parent's list of names may have changed.
        return Ok(Listing::MissingEntries);
    };
    let (raw, owners) = with_owners(reader, raw, |raw, ids| raw.ids(ids)).await?;
    let (sort, now, tree) = (spec.sort, listing::now(), Arc::clone(&spec.tree));
    reader
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            let windows_zone = WindowsTimeZone::local();
            let now = Now {
                now,
                zone,
                windows_zone: windows_zone.as_ref(),
            };
            Listing::Renewed(tree.renewed(raw.into_entries(&owners), sort, now))
        })
        .await
        .map_err(|_| CmdError::Cancelled)
}

async fn read_top(spec: &ListSpec) -> Result<(Read, Option<Arc<Vec<PathBuf>>>), Result<Listing, CmdError>> {
    let reader = &spec.reader;
    let io = |e: std::io::Error| CmdError::user(format!("{}: {e}", spec.root.display()));
    Ok(match &spec.source {
        Source::Dir => match reader.read_dir(&spec.root, "", 0, spec.dots).await {
            Ok(raw) => (Read::Dir(Box::new(raw)), None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Ok(Listing::Gone(io(e)))),
            Err(e) => return Err(Err(io(e))),
        },
        Source::Files { files, .. } => {
            let (paths, made) = match files {
                FileSet::Paths(paths) => (Arc::clone(paths), false),
                FileSet::Picker(rows) => {
                    let (rows, root) = (Arc::clone(rows), spec.root.clone());
                    let paths = reader
                        .cpu
                        .run(
                            Prio::Background,
                            spec.cancel.clone(),
                            move |cancel| match &*rows {
                                Matching::Candidates(rows) => Ok(listing::candidate_paths(rows, &root)),
                                Matching::Files(files) => {
                                    files.paths(cancel, |p| listing::listed_path(p, &root))
                                }
                            },
                        )
                        .await
                        .flatten()
                        .map_err(|_| Err(CmdError::Cancelled))?;
                    (Arc::new(paths), true)
                }
            };
            let raw = reader
                .read_files(&spec.root, Arc::clone(&paths), Some(Arc::clone(&spec.tree)))
                .await
                .map_err(|err| Err(io(err)))?;
            (Read::Files(raw), made.then_some(paths))
        }
    })
}

async fn list_all(spec: &ListSpec) -> Result<Listing, CmdError> {
    let reader = &spec.reader;
    let zone = services::local_zone(&reader.cpu).await;
    let (top, made) = match read_top(spec).await {
        Ok(read) => read,
        Err(listing) => return listing,
    };
    let (subs, errors) = read_subtrees(reader, &spec.subtrees).await;
    let ((top, subs), owners) = with_owners(reader, (top, subs), |(top, subs), ids| {
        match top {
            Read::Dir(raw) => raw.ids(ids),
            Read::Files(raw) => raw.ids(ids),
        }
        for (_, dir) in subs {
            dir.ids(ids);
        }
    })
    .await?;
    let (sort, now) = (spec.sort, listing::now());
    reader
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            let windows_zone = WindowsTimeZone::local();
            let now = Now {
                now,
                zone,
                windows_zone: windows_zone.as_ref(),
            };
            let (top, dirs, file_error) = match top {
                Read::Dir(raw) => (raw.into_entries(&owners), Vec::new(), None),
                Read::Files(mut raw) => {
                    let dirs = raw.take_dirs();
                    let error = raw.error.take();
                    (raw.into_entries(&owners), dirs, error)
                }
            };
            let tree = Tree {
                root: Arc::new(Listed::new(top, sort, now)),
                subtrees: subs
                    .into_iter()
                    .map(|(key, raw)| (key, Arc::new(Listed::new(raw.into_entries(&owners), sort, now))))
                    .collect(),
                dirs: Arc::from(dirs),
            };
            Listing::Full {
                tree,
                paths: made,
                file_error,
                errors,
            }
        })
        .await
        .map_err(|_| CmdError::Cancelled)
}

async fn read_subtrees(
    reader: &Reader,
    subtrees: &[(Arc<str>, PathBuf)],
) -> (Vec<(Arc<str>, RawDir)>, Vec<(Arc<str>, String)>) {
    let reads = subtrees.iter().map(|(key, dir)| async move {
        let depth = u16::try_from(key.matches('/').count() + 1).unwrap_or(u16::MAX);
        let raw = reader.read_dir(dir, &format!("{key}/"), depth, false).await;
        raw.map(|raw| (Arc::clone(key), raw))
            .map_err(|err| (Arc::clone(key), ned_core::files::io_reason(&err)))
    });
    let mut dirs = Vec::new();
    let mut errors = Vec::new();
    for result in join_all(reads).await {
        match result {
            Ok(dir) => dirs.push(dir),
            Err(err) => errors.push(err),
        }
    }
    (dirs, errors)
}

fn deleted_on_disk(cx: &mut Cx<'_>, buf: BufferId) {
    if let Some(b) = cx.editor().buffers.get(buf) {
        let text = format!("{} was deleted on disk", b.name());
        notify(cx, Notification::info(&text));
    }
}

/// After the first listing the connection knows the remote home. Resolve it so `dir.up`
/// can reach its parent.
fn make_root_absolute(ed: &mut Editor, buf: BufferId) {
    let Some(absolute) = state(ed, buf).and_then(|d| absolute_on_host(ed, &d.root)) else {
        return;
    };
    let Some(b) = ed.buffers.get_mut(buf) else {
        return;
    };
    b.dir.clone_from(&absolute);
    if let Some(d) = b.ext.get_mut::<DirState>() {
        d.root.clone_from(&absolute);
    }
    if let Some(title) = path_title(b).map(str::to_owned) {
        ed.buffers.name_from_path(buf, &title, &absolute);
    }
}

/// Release the reader's snapshot before passing the old tree to the reaper.
/// With both references alive, the reaper could finish first and leave the core the final drop.
fn replace_tree(current: &mut Arc<Tree>, snapshot: Arc<Tree>, tree: Tree) -> Arc<Tree> {
    drop(snapshot);
    std::mem::replace(current, Arc::new(tree))
}

fn install_listing(cx: &mut Cx<'_>, buf: BufferId, spec: ListSpec, listed: Result<Listing, CmdError>) {
    let Some(d) = state_mut(cx.editor(), buf).filter(|d| d.epoch == spec.epoch) else {
        return;
    };
    if d.removal_generation != spec.removal_generation {
        // Both the marked keys and the expanded directories may have moved during this read.
        d.sync.want(Relist::Full);
        if let Relist::Added(..) = spec.what {
            d.sync.want(spec.what);
        }
        return;
    }
    if matches!(spec.what, Relist::Full) && matches!(spec.source, Source::Dir) {
        ned_core::redisplay::modeline::set_process(cx.editor(), buf, Vec::new());
    }
    let mut listed = match listed {
        // A directory listed before and gone now (deleted outside ned) keeps what it showed.
        Ok(Listing::Gone(_)) if state(cx.editor(), buf).is_some_and(|d| d.listed == Some(spec.epoch)) => {
            deleted_on_disk(cx, buf);
            rerender(cx, buf);
            return;
        }
        Ok(Listing::Gone(err)) | Err(err) => {
            match state_mut(cx.editor(), buf).and_then(|d| d.sync.visit.as_mut()) {
                // The visit waiting for the listing reports the error itself, so it shows once.
                Some(visit) => visit.failure = Some(err),
                None => cx.editor().report_error("dir", &err),
            }
            rerender(cx, buf);
            return;
        }
        Ok(listed) => listed,
    };
    if let Listing::Full {
        file_error: Some(error),
        ..
    }
    | Listing::Added(_, Some(error)) = &listed
    {
        cx.editor().report_error("dir", &CmdError::user(error.clone()));
    }
    if let Listing::Subtrees(added, errors) = &mut listed {
        // If the parent no longer lists this subtree, its absence is expected.
        errors.retain(|(key, _)| {
            let parent = key.rsplit_once('/').map(|(parent, _)| parent);
            added
                .iter()
                .find(|(read, _)| Some(&**read) == parent)
                .is_none_or(|(_, parent)| parent.get(key).is_some())
        });
    }
    if let Listing::Subtrees(_, errors) = &listed
        && !errors.is_empty()
    {
        cx.editor().message(format!(
            "Could not expand {}. Expand the directory to retry.",
            errors
                .iter()
                .map(|(key, why)| format!("{key}: {why}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if matches!(listed, Listing::Full { .. }) {
        make_root_absolute(cx.editor(), buf);
    }
    let Some(d) = state_mut(cx.editor(), buf) else {
        return;
    };
    // Keep rows inert until a fresh read of the parent reflects the removal or replacement.
    let mut replaced = FxHashSet::default();
    d.removed.retain(|path| {
        let parent = path.parent();
        let keep = match &listed {
            Listing::Full { tree, .. } => {
                !matches!(spec.what, Relist::Full)
                    && !matches!(spec.source, Source::Files { .. })
                    && parent != Some(&spec.root)
                    && !spec
                        .subtrees
                        .iter()
                        .any(|(key, dir)| parent == Some(dir) && tree.subtrees.contains_key(key))
            }
            Listing::Subtrees(added, _) => !spec
                .subtrees
                .iter()
                .any(|(key, dir)| parent == Some(dir) && added.iter().any(|(read, _)| read == key)),
            _ => true,
        };
        if !keep {
            replaced.insert(path.clone());
        }
        keep
    });
    // A replacement invalidates cached subtrees, so track which ones this read supplied.
    let read: FxHashSet<Arc<str>> = match &listed {
        Listing::Full { tree, .. } => tree.subtrees.keys().cloned().collect(),
        Listing::Subtrees(added, _) => added.iter().map(|(key, _)| Arc::clone(key)).collect(),
        _ => FxHashSet::default(),
    };
    let first_directory_rows = d.listed.is_none() && d.is_dir_listing();
    let tree = match listed {
        Listing::Full {
            mut tree,
            paths,
            errors,
            ..
        } => {
            if let Relist::Directories(dirs) = &spec.what {
                tree.subtrees.extend(
                    d.tree
                        .subtrees
                        .iter()
                        .filter(|(key, _)| !dirs.iter().any(|(k, _)| k == *key))
                        .map(|(k, v)| (k.clone(), v.clone())),
                );
            }
            Arc::make_mut(&mut d.subtree_errors).extend(errors);
            d.listed = Some(spec.epoch);
            if let Some(visit) = &mut d.sync.visit {
                // Only a successful root read can supersede a failed visit.
                visit.failure = None;
            }
            // Subtrees expanded during this read still await their own listings.
            d.subtrees.retain(|(key, _)| {
                !spec.subtrees.iter().any(|(listed, _)| listed == key) || tree.subtrees.contains_key(key)
            });
            if let (Some(paths), Source::Files { files, .. }) = (paths, &mut d.source) {
                *files = FileSet::Paths(paths);
            }
            tree
        }
        Listing::Subtrees(added, errors) => {
            Arc::make_mut(&mut d.subtree_errors).extend(errors);
            // A subtree read with its parent may exist only in the parent's new listing.
            let listed: FxHashSet<Arc<str>> = added.iter().map(|(key, _)| Arc::clone(key)).collect();
            let in_parent = |key: &str| {
                key.rsplit_once('/')
                    .is_some_and(|(parent, _)| listed.contains(parent))
            };
            let added: Vec<_> = added
                .into_iter()
                .filter(|(key, _)| d.has_subtree(key) && (d.tree.get(key).is_some() || in_parent(key)))
                .collect();
            if let Relist::Directories(asked) = &spec.what {
                d.subtrees.retain(|(key, _)| {
                    !asked.iter().any(|(k, _)| k == key) || added.iter().any(|(k, _)| k == key)
                });
            }
            d.tree.with(added)
        }
        Listing::Resorted(tree) | Listing::Renewed(tree) | Listing::Added(tree, _) => tree,
        Listing::MissingEntries => {
            if let Relist::Entries(entries) = &spec.what {
                let dirs = d.listed_dirs(entries.iter().filter_map(|entry| entry.path.parent()));
                if !dirs.is_empty() {
                    d.sync.want(Relist::Directories(dirs));
                }
            }
            return;
        }
        Listing::Gone(_) => return,
    };
    // A directory removed from a refreshed parent takes its entire expanded branch with it.
    d.subtrees.retain(|(key, _)| {
        let mut parent = Some(key.as_ref());
        while let Some(path) = parent {
            if tree.get(path).is_some_and(|entry| !entry.is_dir) {
                return false;
            }
            let listing = path
                .rsplit_once('/')
                .map_or(Some(&tree.root), |(p, _)| tree.subtrees.get(p));
            if listing.is_some_and(|l| l.get(path).is_none()) {
                return false;
            }
            parent = path.rsplit_once('/').map(|(p, _)| p);
        }
        true
    });
    // A subtree may have been folded during the read.
    let tree = if tree.subtrees.keys().all(|key| d.has_subtree(key)) {
        tree
    } else {
        tree.keeping(|key| d.has_subtree(key))
    };
    // Reread a replacement directory before showing its children or allowing operations on them.
    let changed = d.changed_subtrees(&tree, &replaced);
    let below = |key: &str| changed.iter().any(|dir| **dir == *key || is_inside(key, dir));
    let mut unread = Vec::new();
    for (key, dir) in d.subtrees.iter().filter(|(key, _)| below(key)) {
        // The watch still follows the old directory.
        d.watches.remove(dir);
        if !read.contains(key) {
            unread.push((Arc::clone(key), dir.clone()));
        }
    }
    let tree = if unread.is_empty() {
        tree
    } else {
        tree.keeping(|key| !unread.iter().any(|(k, _)| **k == *key))
    };
    Arc::make_mut(&mut d.subtree_errors)
        .retain(|key, _| tree.get(key).is_some_and(|entry| entry.is_dir) && !tree.subtrees.contains_key(key));
    let gone: Vec<Arc<str>> = d
        .marks
        .keys()
        .filter(|key| match tree.get(key) {
            None => !d.awaits_listing(&tree, key),
            // An operation already moved its own marks. An outside replacement gets none.
            Some(new) => d.tree.get(key).is_some_and(|old| {
                old.path == new.path
                    && !old.same_entry(new)
                    && !new.path.ancestors().any(|p| replaced.contains(p))
            }),
        })
        .cloned()
        .collect();
    for key in &gone {
        d.set_mark(key, None);
    }
    if !unread.is_empty() {
        d.sync.want(Relist::Directories(unread));
    }
    if let Relist::Added(paths, _) = spec.what
        && let Source::Files {
            files: FileSet::Paths(all),
            header,
            ..
        } = &mut d.source
    {
        drop(spec.source);
        Arc::make_mut(all).extend(paths);
        *header = Some(Arc::from(format!("Searching…  {} files so far", all.len())));
    }
    defer_drop(replace_tree(&mut d.tree, spec.tree, tree));
    d.sync.wanted += 1;
    rewatch(cx, buf);
    collapse::listed(cx.editor(), buf);
    if first_directory_rows {
        hold_frame(cx, buf);
    }
}

fn rendered(cx: &mut Cx<'_>, buf: BufferId, version: u64, drawn: Option<Drawn>) {
    // Outside a held frame, the after-command and `view.visible_range` hooks handle the header.
    let shown_anew = cx.gate().holds_frame_for(buf);
    let ed = cx.editor();
    let deferred = drawn.is_none() && list::editable::is_editing(ed, buf);
    let text_version = ed.buffers.get(buf).map(ned_core::buffer::Buffer::version);
    let Some(d) = state_mut(ed, buf) else {
        return;
    };
    d.sync.rendering = None;
    if deferred {
        // next_step keeps the waiters and requests a refresh when the edit ends.
        return;
    }
    d.sync.rendered = d.sync.rendered.max(version);
    let Some(Drawn {
        narrowed,
        counts,
        heads,
    }) = drawn
    else {
        return;
    };
    if d.is_dir_listing() && d.listed == Some(d.epoch) && d.removed.is_empty() {
        d.sync.notify(d.sync.reading_for);
    }
    d.counts = Some(counts);
    d.sync.bulk_marks = false;
    let report_omit = version == d.sync.wanted && std::mem::take(&mut d.report_omit);
    d.narrowed = narrowed.map(|mut index| {
        index.version = text_version;
        index
    });
    let searching = matches!(
        d.source,
        Source::Files {
            search: Some(_),
            header: Some(_),
            ..
        }
    );
    let awaiting_file = searching && d.tree.root.entries.is_empty();
    let spot = d
        .spot
        .take_if(|(_, spot, at)| version >= *at && !(awaiting_file && *spot == Spot::FirstFile));
    if report_omit {
        ed.message(match counts.omitted {
            0 => "(Nothing to omit)".to_owned(),
            1 => "Omitted 1 line".to_owned(),
            n => format!("Omitted {n} lines"),
        });
    }
    settle_heads(ed, buf, &heads);
    if let Some((view, spot, _)) = spot {
        let stayed = match &spot {
            Spot::Result { from, .. } | Spot::SearchFirst(from) => {
                OpPoint::capture(ed, view, buf).is_some_and(|now| from.same_selection(&now))
            }
            _ => true,
        };
        if stayed {
            let first = matches!(spot, Spot::FirstFile | Spot::SearchFirst(_));
            if !place(ed, view, buf, &spot) && !first {
                place(ed, view, buf, &Spot::FirstFile);
            }
            if searching
                && first
                && let Some(point) = OpPoint::capture(ed, view, buf)
                && let Some(d) = state_mut(ed, buf)
            {
                d.spot = Some((view, Spot::SearchFirst(point), version + 1));
            }
        }
    }
    refresh_header(ed, buf);
    if shown_anew {
        look::leave_headers(ed, buf);
    }
    collapse::redecorate(cx, buf);
}

/// Mapping text edits preserves the selection ID. Section restoration calls
/// SelectionSet::restore once, replacing the set and counting one write.
/// Carry those selections through the final name adjustment as well.
fn settle_heads(ed: &mut Editor, buf: BufferId, heads: &[Heads]) {
    ed.flush(buf);
    let mut mapped = Vec::new();
    for before in heads {
        if let (Owner::View(view), Some(start)) = (before.of, before.selection)
            && let Some(v) = ed.views.get(view).filter(|v| v.buffer == buf)
        {
            let end = selection_id(&v.sels);
            if start == end || (start.0 != end.0 && start.1 + 1 == end.1) {
                mapped.push((view, start));
            }
        }
    }
    adjust_names(ed, buf, heads, &mapped);
    let mapped = mapped
        .into_iter()
        .filter_map(|(view, start)| {
            let end = selection_id(&ed.views.get(view)?.sels);
            Some((state(ed, buf)?.before_render(start), end))
        })
        .collect();
    if let Some(d) = state_mut(ed, buf) {
        d.mapped = mapped;
    }
}

fn positions(ed: &Editor, buf: BufferId) -> impl Iterator<Item = (Owner, Vec<Pos>)> {
    let heads = |sels: &SelectionSet| sels.as_slice().iter().map(|sel| sel.head).collect();
    let views = ed.views.iter().filter(move |(_, v)| v.buffer == buf);
    let left = ed.buffers.get(buf).and_then(|b| b.last_sels.as_ref());
    views
        .map(move |(view, v)| (Owner::View(view), heads(&v.sels)))
        .chain(left.map(move |sels| (Owner::Buffer, heads(sels))))
        .chain(ned_core::view::history::points(ed, buf).map(|(point, at)| (Owner::Point(point), vec![at])))
}

fn heads_of(ed: &Editor, buf: BufferId) -> Vec<Heads> {
    let head = |at: Pos| {
        let line = entry_line_at(ed, buf, at);
        Head {
            on_name: line
                .as_ref()
                .is_some_and(|l| name_start(ed, buf, l.key) == Some(at)),
            item: line.as_ref().map(|l| l.key),
            entry: line.map(|l| Arc::clone(&l.tag.entry.key)),
        }
    };
    positions(ed, buf)
        .map(|(of, heads)| Heads {
            of,
            heads: heads.into_iter().map(head).collect(),
            selection: match of {
                Owner::View(view) => ed.views.get(view).map(|v| selection_id(&v.sels)),
                _ => None,
            },
        })
        .collect()
}

/// A window opened during the render inherits the buffer's selections.
/// If heads merged, the old positions no longer correspond one to one.
fn adjust_names(ed: &mut Editor, buf: BufferId, before: &[Heads], mapped: &[(ViewId, SelectionId)]) {
    let moved = positions(ed, buf).filter_map(|(of, heads)| {
        let found = |of: Owner| before.iter().find(|h| h.of == of);
        let was = found(of)
            .or_else(|| found(Owner::Buffer))
            .filter(|was| was.heads.len() == heads.len())?;
        let unmoved = matches!(of, Owner::View(view) if mapped.iter().any(|&(id, _)| id == view));
        let names: Vec<Option<Pos>> = heads
            .into_iter()
            .zip(&was.heads)
            .map(|(at, head)| {
                let line = entry_line_at(ed, buf, at);
                if !head.on_name && head.entry.as_ref() == line.as_ref().map(|l| &l.tag.entry.key) {
                    return None;
                }
                // An insertion before a row can leave point on the inserted row. Follow the
                // surviving item unless the user moved again during the render.
                head.item
                    .filter(|_| unmoved)
                    .and_then(|item| name_start(ed, buf, item))
                    .or_else(|| name_start(ed, buf, line?.key))
                    .filter(|&name| name != at)
            })
            .collect();
        names.iter().any(Option::is_some).then_some((of, names))
    });
    for (of, names) in moved.collect::<Vec<_>>() {
        let sels = match of {
            Owner::View(view) => ed.views.get_mut(view).map(|v| &mut v.sels),
            Owner::Buffer => ed.buffers.get_mut(buf).and_then(|b| b.last_sels.as_mut()),
            Owner::Point(point) => {
                if let (Some(b), [Some(name)]) = (ed.buffers.get_mut(buf), &names[..]) {
                    b.derived().anchors.set(point, *name);
                }
                continue;
            }
        };
        if let Some(sels) = sels {
            sels.update(|i, sel| {
                if let Some(&Some(name)) = names.get(i) {
                    sel.head = name;
                    sel.goal = None;
                }
            });
        }
    }
}

fn refresh_header(ed: &mut Editor, buf: BufferId) {
    show_free_space(ed, buf, free_space(ed, buf));
    look::refresh(ed, buf);
}

fn header_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let listings: Vec<_> = all(cx.editor()).map(|(buf, _)| buf).collect();
    for buf in listings {
        read_free_space(cx, buf);
        refresh_header(cx.editor(), buf);
    }
    Ok(Value::Nil)
}

/// A newer request or a change of root supersedes the free space reading.
fn read_free_space(cx: &mut Cx<'_>, buf: BufferId) {
    let ed = cx.editor();
    let view = ViewId::default();
    let enabled = opt(ed, HEADER_DETAILS, buf, view) && opt(ed, FREE_SPACE_SHOWN, buf, view);
    let Some(d) = state_mut(ed, buf) else { return };
    if let Some(task) = d.free_request.take() {
        task.cancel();
    }
    if !enabled || !d.is_dir_listing() {
        d.free = None;
        return;
    }
    let root = d.root.clone();
    let epoch = d.epoch;
    let task = cx.spawn(TaskScope::Detached, "dir.free-space", move |core| {
        Box::pin(async move {
            let free = core.services().vfs.free_space(&root).await.ok();
            let _ = core.update(|cx| {
                let ed = cx.editor();
                if let Some(d) = state_mut(ed, buf).filter(|d| d.epoch == epoch) {
                    d.free = free;
                    d.free_request = None;
                    refresh_header(ed, buf);
                }
            });
        })
    });
    if let Some(d) = state_mut(cx.editor(), buf) {
        d.free_request = Some(task);
    }
}

pub(crate) fn free_space(ed: &Editor, buf: BufferId) -> Option<u64> {
    let view = ViewId::default();
    state(ed, buf)?
        .free
        .filter(|_| opt(ed, HEADER_DETAILS, buf, view) && opt(ed, FREE_SPACE_SHOWN, buf, view))
}

const FREE_SPACE: &str = "dir.free-space";

/// Use virtual text so the header's text stays the directory and its colon.
fn show_free_space(ed: &mut Editor, buf: BufferId, free: Option<u64>) {
    let Some(ns) = ed.reg.namespaces.id(FREE_SPACE) else {
        return;
    };
    ed.flush(buf);
    let Some(b) = ed.buffers.get_mut(buf) else {
        return;
    };
    let at = b.text().line_range(0).end;
    let shown = free.map(|free| Decoration {
        range: at..at,
        kind: DecorKind::Inline {
            text: StyledText::plain(
                &format!(" ({} available)", human_readable(free, SizeFlavor::Iec, " ")),
                None,
            ),
            side: Side::After,
            cursor: CursorRel::BeforeText,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    });
    b.derived().decor.replace(ns, None, shown.into_iter().collect());
}

async fn render(core: &AsyncCx, buf: BufferId, spec: RenderSpec) -> Option<Drawn> {
    let generation = spec.generation;
    let shown = spec.shown;
    let drawn = Arc::new(Mutex::new(Drawn::default()));
    let slot = Arc::clone(&drawn);
    let found = Arc::clone(&drawn);
    let build = move |_| {
        let (blocks, narrowed, counts) = blocks(&shown);
        if let Ok(mut slot) = slot.lock() {
            slot.narrowed = narrowed;
            slot.counts = counts;
        }
        keyed_doc(&blocks)
    };
    // Point can move while the pool builds the document. Capture it just before applying the patch.
    let before = move |ed: &mut Editor| {
        ed.flush(buf);
        if let Ok(mut slot) = found.lock() {
            slot.heads = heads_of(ed, buf);
        }
    };
    let current = || !spec.cancel.is_cancelled();
    let mode = if spec.bulk_marks {
        RenderMode::Prepared {
            priority: Prio::Interactive,
            current: &current,
        }
    } else {
        RenderMode::Streaming
    };
    let report = cancellable(
        &spec.cancel,
        render_doc_with_mode(core, buf, generation, mode, build, before),
    )
    .await
    .ok()?;
    let drawn = drawn
        .lock()
        .map(|mut slot| std::mem::take(&mut *slot))
        .unwrap_or_default();
    report.ok().flatten().map(|_| drawn)
}

/// Keep narrowing highlights out of block runs so narrowing further leaves surviving blocks unchanged.
fn blocks(spec: &Shown) -> (Vec<KeyedBlock>, Option<NarrowIndex>, Counts) {
    let pattern = spec
        .filter
        .as_deref()
        .map(|f| Pattern::compile(f, &PatternConfig::default()));
    let mut out = Vec::with_capacity(spec.tree.len() + 1);
    let mut names = Vec::new();
    let mut counts = Counts::default();
    let header = header_block(&spec.header, spec.faces);
    let mut at = header.text.len() + 1;
    out.push(header);
    if let Some(export) = &spec.export {
        // Keep the header on the first line where the listing reads it.
        let mut block = KeyedBlock::new(EXPORT_KEY, &format!("  {export}"));
        block.item = Some(Item::new(ItemKind::Entry).with_flags(ItemFlags::SKIP));
        at += block.text.len() + 1;
        out.push(block);
    }
    for (entry, line) in spec.tree.walk() {
        let omitted = spec.omit.as_ref().is_some_and(|o| o.hides(entry));
        counts.omitted += usize::from(omitted);
        if omitted
            || (spec.revealed.as_ref() != Some(&entry.key)
                && pattern.as_ref().is_some_and(|p| !p.is_match(&entry.ls.name)))
        {
            continue;
        }
        if !entry.is_dots() {
            if entry.is_dir {
                counts.dirs += 1;
            } else {
                counts.files += 1;
            }
        }
        let mark = spec.marks.get(&entry.key).copied().unwrap_or(' ');
        counts.change_mark(' ', mark);
        let (block, name) = entry_block(entry, line, mark, spec);
        if pattern.is_some() {
            names.push((at + name.start, name.len(), Arc::clone(entry)));
        }
        at += block.text.len() + 1;
        out.push(block);
    }
    let index = pattern.map(|pattern| {
        pattern.prepare_highlights();
        NarrowIndex::new(Arc::new(pattern), names)
    });
    (out, index, counts)
}

/// Tests and benchmarks build blocks on the calling thread. Normal renders use the CPU pool.
pub fn render_blocks(ed: &Editor, buf: BufferId) -> Option<Vec<KeyedBlock>> {
    let faces = ed.ext.get::<Faces>().copied()?;
    Some(blocks(&Shown::of(state(ed, buf)?, faces)).0)
}

fn header_block(header: &str, faces: Faces) -> KeyedBlock {
    let mut block = KeyedBlock::new(HEADER_KEY, header);
    block.runs.push((2..header.len() - 1, face(faces.header)));
    block.item = Some(Item::new(ItemKind::Entry).with_flags(ItemFlags::SKIP));
    block
}

fn entry_block(entry: &Arc<Entry>, line: &Line, mark: char, spec: &Shown) -> (KeyedBlock, Range<usize>) {
    let faces = spec.faces;
    let mut text = String::with_capacity(line.text.len() + 8);
    text.push(mark);
    text.push(' ');
    for _ in 0..entry.depth {
        text.push_str(SUBTREE_PREFIX);
    }
    let base = text.len();
    let (name, link, columns) = if spec.details {
        text.push_str(&line.text);
        let shift = |r: &Range<usize>| base + r.start..base + r.end;
        (
            shift(&line.name),
            line.link.as_ref().map(shift),
            Some((
                shift(&line.mode),
                line.perms.as_ref().map(shift),
                shift(&line.size),
                shift(&line.date),
            )),
        )
    } else {
        text.push_str(&line.text[line.name.start..]);
        let shift = |r: &Range<usize>| base + r.start - line.name.start..base + r.end - line.name.start;
        (shift(&line.name), line.link.as_ref().map(shift), None)
    };
    let mut runs = Vec::new();
    if mark != ' ' {
        runs.push((0..mark.len_utf8(), face(faces.mark)));
    }
    if let Some(f) = faces.name(entry, mark) {
        runs.push((name.clone(), face(f)));
    }
    if let Some(reason) = spec.subtree_errors.get(&entry.key) {
        let from = text.len();
        text.push_str(&format!("  [Could not expand: {reason}]"));
        runs.push((from..text.len(), face(faces.broken)));
    }
    let tag = Tag {
        entry: Arc::clone(entry),
        name: name.clone(),
        link,
        mode: columns.as_ref().map(|(mode, ..)| mode.clone()),
        perms: columns.as_ref().and_then(|(_, perms, ..)| perms.clone()),
        size: columns.as_ref().map(|(_, _, size, _)| size.clone()),
        date: columns.map(|(.., date)| date),
        open: entry.is_dir && spec.tree.subtrees.contains_key(&entry.key),
    };
    let target = if entry.is_dir {
        list::Target::Dir(entry.path.clone())
    } else {
        list::Target::Location {
            file: list::FileRef::Path(entry.path.clone()),
            at: list::LocPos::Byte(0),
            end: None,
        }
    };
    let block = KeyedBlock {
        key: Arc::clone(&entry.key),
        text,
        runs,
        stamp: Some(tag.stamp()),
        item: Some(
            Item::new(ItemKind::Entry)
                .with_target(target)
                .with_mouse(tag.name.clone())
                .with_payload(Arc::new(tag)),
        ),
    };
    (block, name)
}

impl Tag {
    /// A metadata change can leave the displayed text identical. Hash every field to invalidate
    /// stale tags, and destructure exhaustively so new fields cannot be missed.
    fn stamp(&self) -> u64 {
        let Tag {
            entry,
            name,
            link,
            mode,
            perms,
            size,
            date,
            open,
        } = self;
        let Entry {
            key,
            path,
            id,
            entry_time,
            ls,
            is_dir,
            broken,
            depth,
        } = &**entry;
        let mut h = FxHasher::default();
        (key, path, id, entry_time, ls, is_dir, broken, depth).hash(&mut h);
        (name, link, mode, perms, size, date, open).hash(&mut h);
        h.finish()
    }
}

pub(crate) fn face(f: FaceId) -> SpanProps {
    SpanProps {
        face: Some(f),
        ..SpanProps::default()
    }
}

/// Watch subdirectory times too, since changing their contents can move them in date order.
pub(crate) fn rewatch(cx: &mut Cx<'_>, buf: BufferId) {
    let services = cx.services().clone();
    let ed = cx.editor();
    let Some(d) = state_mut(ed, buf) else {
        return;
    };
    let mut dirs = FxHashSet::default();
    if d.is_dir_listing() && !ned_platform::fs::ssh::is_remote(&d.root) {
        dirs.insert(d.root.clone());
        dirs.extend(d.subtrees.iter().map(|(_, dir)| dir.clone()));
    }
    d.watches.retain(|dir, _| dirs.contains(dir));
    for root in dirs {
        d.watches.entry(root.clone()).or_insert_with(|| {
            let sender = services.core.clone();
            let watched = root.clone();
            let sink: FsSink = Arc::new(move |batch| {
                let watched = watched.clone();
                sender.apply("dir.watch", move |cx| changed(cx, buf, &watched, &batch));
            });
            services.watch.subscribe(
                WatchSpec {
                    root,
                    depth: Depth::Listing,
                    filter: None,
                    debounce: WATCH_DEBOUNCE,
                    max_latency: WATCH_LATENCY,
                },
                sink,
            )
        });
    }
}

fn changed(cx: &mut Cx<'_>, buf: BufferId, dir: &Path, batch: &FsBatch) {
    let editing = list::editable::is_editing(cx.editor(), buf);
    let Some(d) = state_mut(cx.editor(), buf) else {
        return;
    };
    let Some(key) = d.directory_key(dir) else { return };
    let read = if batch.rescan {
        Relist::Full
    } else if let Some(entries) = changed_in_place(d, batch) {
        if entries.is_empty() {
            return;
        }
        Relist::Entries(entries)
    } else {
        Relist::Directories(vec![(key, dir.to_owned())])
    };
    d.sync.want(read);
    if editing || batch.rescan {
        refresh_from_watch(cx, buf);
    } else {
        kick(cx, buf);
    }
}

fn changed_in_place(d: &DirState, batch: &FsBatch) -> Option<Vec<Arc<Entry>>> {
    let mut entries: Vec<Arc<Entry>> = Vec::new();
    for change in &batch.changes {
        if !matches!(change.kind, ChangeKind::Modified | ChangeKind::Metadata) {
            return None;
        }
        let entry = d.tree.get(&key_in(d, &change.path)?)?;
        if !entries.iter().any(|e| e.key == entry.key) {
            entries.push(Arc::clone(entry));
        }
    }
    Some(entries)
}

/// Until the refresh lands, rows for removed or replaced paths must reject operations.
pub(crate) fn refresh_dirs(
    cx: &mut Cx<'_>,
    dirs: &[PathBuf],
    gone: &[PathBuf],
) -> Vec<oneshot::Receiver<()>> {
    let updates: Vec<_> = all(cx.editor())
        .filter_map(|(buf, d)| {
            if d.is_dir_listing() {
                let dirs = d.listed_dirs(dirs.iter().map(PathBuf::as_path));
                (!dirs.is_empty()).then_some((buf, Relist::Directories(dirs)))
            } else {
                (dirs.iter().any(|dir| d.lists(dir)) || gone.iter().any(|path| d.lists_inside(path)))
                    .then_some((buf, Relist::Full))
            }
        })
        .collect();
    let mut painted = Vec::new();
    for (buf, read) in updates {
        let Some(d) = state_mut(cx.editor(), buf) else {
            continue;
        };
        if !gone.is_empty() {
            d.removal_generation += 1;
            let relevant = gone.iter().filter(|path| match &read {
                Relist::Directories(dirs) => dirs.iter().any(|(_, dir)| path.parent() == Some(dir)),
                _ => true,
            });
            d.removed.extend(relevant.cloned());
        }
        d.sync.want(read);
        painted.push(d.sync.wait());
        kick(cx, buf);
    }
    painted
}

/// Returns expanded links that lead elsewhere after the moves.
pub(crate) fn follow_moves(cx: &mut Cx<'_>, moves: &MoveIndex<'_>, visits: &MoveVisits) -> Vec<PathBuf> {
    let mut redirected = Vec::new();
    if moves.steps.is_empty() {
        return redirected;
    }
    let sources: FxHashSet<&Path> = moves.steps.iter().map(|(from, _)| from.as_path()).collect();
    move_marks(cx.editor(), moves);
    // Keep expanded directories with their child marks. Both the paths used for
    // reads and the relative keys used for rows must follow a rename.
    let expanded: Vec<_> = all(cx.editor())
        .filter(|(_, d)| d.subtrees.iter().any(|(_, path)| touched(path, &sources)))
        .map(|(buf, _)| buf)
        .collect();
    for buf in expanded {
        let Some(d) = state_mut(cx.editor(), buf) else {
            continue;
        };
        let Some(root) = surviving(&d.root, moves) else {
            continue;
        };
        let mut seen = FxHashSet::default();
        d.subtrees.retain_mut(|(key, dir)| {
            if let Some(new) = moved(dir, moves) {
                // A relative link can lead elsewhere even though its text stayed the same.
                if let Some(target) = d.tree.get(key).and_then(|e| e.ls.link.as_deref()) {
                    let old = expand(dir.parent().unwrap_or(dir), target);
                    let now = expand(new.parent().unwrap_or(&new), target);
                    if surviving(&old, moves).as_ref() != Some(&now) {
                        redirected.push(new.clone());
                    }
                }
                let Some(relative) = key_below(&root, &new) else {
                    return false;
                };
                *key = Arc::from(relative);
                *dir = new;
            }
            seen.insert(Arc::clone(key))
        });
    }
    let replaced: Vec<BufferId> = all(cx.editor())
        .filter(|(_, d)| d.is_dir_listing() && fate(&d.root, moves) == Fate::Replaced)
        .map(|(buf, _)| buf)
        .collect();
    list_what_is_there(cx, replaced);
    let moved_dirs: Vec<(BufferId, PathBuf)> = all(cx.editor())
        .filter(|(_, d)| touched(&d.root, &sources))
        .filter_map(|(buf, d)| Some((buf, moved(&d.root, moves)?)))
        .collect();
    for (buf, root) in moved_dirs {
        let Some(b) = cx.editor().buffers.get_mut(buf) else {
            continue;
        };
        b.dir.clone_from(&root);
        if let Some(d) = b.ext.get_mut::<DirState>() {
            // Its rows name the old place, where another directory may be now.
            let old = std::mem::replace(&mut d.root, root.clone());
            d.removal_generation += 1;
            d.removed.insert(old);
            d.named = false;
            if let Some(task) = d.name_request.take() {
                task.cancel();
            }
            d.epoch += 1;
            if d.is_dir_listing() {
                let side = d.side;
                let name = cached_listing_title(cx.editor(), &root, side);
                cx.editor().buffers.name_from_path(buf, &name, &root);
            }
        }
        rewatch(cx, buf);
        relist(cx.editor(), buf);
        kick(cx, buf);
    }
    retarget_visiting(cx, moves, &sources, visits);
    redirected
}

/// Drop restored placeholders too, since visiting a removed file could recreate its directory.
/// Recheck visiting buffers even when they have no watch.
pub(crate) fn follow_removals(cx: &mut Cx<'_>, removed: &[PathBuf]) {
    if removed.is_empty() {
        return;
    }
    let sources: FxHashSet<&Path> = removed.iter().map(PathBuf::as_path).collect();
    let ed = cx.editor();
    let going: Vec<BufferId> = all(ed)
        .filter(|&(buf, d)| {
            d.is_dir_listing() && touched(&d.root, &sources) && !list::editable::is_editing(ed, buf)
        })
        .map(|(buf, _)| buf)
        .chain(session::placeholders_in(ed, |path| touched(path, &sources)))
        .collect();
    for buf in going {
        ed.kill_buffer(buf);
    }
    let visiting: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, b)| b.file.as_ref().is_some_and(|f| touched(&f.path, &sources)))
        .map(|(id, _)| id)
        .collect();
    for buf in visiting {
        ned_core::files::sync::requeue(cx, buf);
    }
}

pub(crate) fn touched(path: &Path, sources: &FxHashSet<&Path>) -> bool {
    path.ancestors().any(|a| sources.contains(a))
}

#[derive(Debug, PartialEq, Eq)]
enum Fate {
    Stays,
    Moved(PathBuf),
    Replaced,
}

fn replace_prefix(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(from).ok()?;
    // Joining an empty suffix would add a trailing slash to a file name.
    Some(if rest.as_os_str().is_empty() {
        to.to_owned()
    } else {
        to.join(rest)
    })
}

/// Only moves of a path or its ancestors can change its fate. Index both ends
/// so an overwrite also retires marks on the previous destination.
pub(crate) struct MoveIndex<'a> {
    steps: &'a [(PathBuf, PathBuf)],
    at: FxHashMap<&'a Path, SmallVec<[usize; 1]>>,
}

impl<'a> MoveIndex<'a> {
    pub(crate) fn new(steps: &'a [(PathBuf, PathBuf)]) -> Self {
        let mut at: FxHashMap<&Path, SmallVec<[usize; 1]>> = FxHashMap::default();
        for (i, (from, to)) in steps.iter().enumerate() {
            at.entry(from).or_default().push(i);
            at.entry(to).or_default().push(i);
        }
        Self { steps, at }
    }
}

/// Replay just the relevant moves in execution order, including temporary names.
fn fate(path: &Path, moves: &MoveIndex<'_>) -> Fate {
    let mut at: Option<PathBuf> = None;
    let mut next = 0;
    loop {
        let current = at.as_deref().unwrap_or(path);
        let Some(&i) = current
            .ancestors()
            .filter_map(|part| {
                let steps = moves.at.get(part)?;
                steps.get(steps.partition_point(|&i| i < next))
            })
            .min()
        else {
            break;
        };
        let (from, to) = &moves.steps[i];
        let Some(new) = replace_prefix(current, from, to) else {
            return Fate::Replaced;
        };
        at = Some(new);
        next = i + 1;
    }
    at.map_or(Fate::Stays, Fate::Moved)
}

/// Where `path` is after `moves` ([`fate`]). `None` when none moved it, or another file took its place.
pub(crate) fn moved(path: &Path, moves: &MoveIndex<'_>) -> Option<PathBuf> {
    match fate(path, moves) {
        Fate::Moved(to) => Some(to),
        Fate::Stays | Fate::Replaced => None,
    }
}

/// Where to apply further edits to this entry. A replacement gets none.
pub(crate) fn surviving(path: &Path, moves: &MoveIndex<'_>) -> Option<PathBuf> {
    match fate(path, moves) {
        Fate::Stays => Some(path.to_owned()),
        Fate::Moved(to) => Some(to),
        Fate::Replaced => None,
    }
}

fn move_marks(ed: &mut Editor, moves: &MoveIndex<'_>) {
    change_marks(ed, |d, path| match fate(path, moves) {
        Fate::Stays => None,
        Fate::Replaced => Some(None),
        Fate::Moved(to) => {
            let root = moved(&d.root, moves);
            Some(key_below(root.as_deref().unwrap_or(&d.root), &to))
        }
    });
}

pub(crate) fn follow_replaced(cx: &mut Cx<'_>, paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let paths: FxHashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
    change_marks(cx.editor(), |_, path| touched(path, &paths).then_some(None));
    let inside = listings_inside(cx.editor(), &paths);
    list_what_is_there(cx, inside);
}

fn listings_inside(ed: &Editor, paths: &FxHashSet<&Path>) -> Vec<BufferId> {
    all(ed)
        .filter(|(_, d)| d.is_dir_listing() && touched(&d.root, paths))
        .map(|(buf, _)| buf)
        .collect()
}

/// Restart watches because they still follow the replaced directories.
fn list_what_is_there(cx: &mut Cx<'_>, bufs: Vec<BufferId>) {
    for buf in bufs {
        if let Some(d) = state_mut(cx.editor(), buf) {
            d.removal_generation += 1;
            d.removed.insert(d.root.clone());
            d.watches.clear();
        }
        rewatch(cx, buf);
        relist(cx.editor(), buf);
        kick(cx, buf);
    }
}

/// `None` leaves the mark alone. `Some(None)` drops it.
fn change_marks(ed: &mut Editor, change: impl Fn(&DirState, &Path) -> Option<Option<String>>) {
    let bufs: Vec<BufferId> = all(ed).map(|(b, _)| b).collect();
    for buf in bufs {
        let Some(d) = state_mut(ed, buf).filter(|d| !d.marks.is_empty()) else {
            continue;
        };
        let changed: Vec<(Arc<str>, Option<String>, char)> = d
            .marks
            .iter()
            .filter_map(|(key, mark)| {
                let new = change(d, &d.tree.get(key)?.path)?;
                Some((Arc::clone(key), new, *mark))
            })
            .collect();
        if changed.is_empty() {
            continue;
        }
        for (old, _, _) in &changed {
            d.set_mark(old, None);
        }
        for (_, new, mark) in changed {
            if let Some(new) = new {
                d.set_mark(&Arc::from(new), Some(mark));
            }
        }
    }
}

pub(crate) fn follow_links(cx: &mut Cx<'_>, mut links: Vec<PathBuf>, changed: &[PathBuf]) -> Vec<PathBuf> {
    if links.is_empty() && changed.is_empty() {
        return links;
    }
    let mut affected: FxHashSet<PathBuf> = links.iter().chain(changed).cloned().collect();
    loop {
        let before = links.len();
        for (_, d) in all(cx.editor()) {
            for (key, dir) in &d.subtrees {
                // Moved links were checked at their old paths before the keys changed.
                let Some(target) = d
                    .tree
                    .get(key)
                    .filter(|e| e.path == *dir)
                    .and_then(|e| e.ls.link.as_deref())
                else {
                    continue;
                };
                let target = expand(dir.parent().unwrap_or(dir), target);
                if target.ancestors().any(|path| affected.contains(path)) && affected.insert(dir.clone()) {
                    links.push(dir.clone());
                }
            }
        }
        if links.len() == before {
            break;
        }
    }
    if links.is_empty() {
        return links;
    }
    let through: FxHashSet<&Path> = links.iter().map(PathBuf::as_path).collect();
    // The marks may already have their new keys while the tree still holds the old paths.
    let marked: Vec<_> = all(cx.editor())
        .filter(|(_, d)| !d.marks.is_empty())
        .map(|(buf, _)| buf)
        .collect();
    for buf in marked {
        let Some(d) = state_mut(cx.editor(), buf) else {
            continue;
        };
        if touched(&d.root, &through) {
            d.clear_marks();
        } else {
            let keys: Vec<_> = links
                .iter()
                .filter_map(|link| key_in(d, link).map(Arc::from))
                .collect();
            d.clear_marks_below(&keys);
        }
    }
    let inside = listings_inside(cx.editor(), &through);
    list_what_is_there(cx, inside);
    links
}

pub(crate) fn key_in(d: &DirState, path: &Path) -> Option<String> {
    key_below(&d.root, path)
}

fn key_below(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    Some(listing::key_of_rel(rel))
}

/// Use the entry spelling checked before the first move.
fn retarget_visiting(
    cx: &mut Cx<'_>,
    moves: &MoveIndex<'_>,
    sources: &FxHashSet<&Path>,
    visits: &MoveVisits,
) {
    let visiting: Vec<(BufferId, PathBuf)> = cx
        .editor()
        .buffers
        .iter()
        .filter_map(|(id, b)| {
            let path = visits.source(&b.file.as_ref()?.path);
            if !touched(&path, sources) {
                return None;
            }
            Some((id, moved(&path, moves)?))
        })
        .collect();
    visits.moved_to(cx, visiting);
}

pub fn open_dir(cx: &mut Cx<'_>, dir: &Path) -> Result<BufferId, CmdError> {
    let dir = ned_core::project::root::normalize(dir);
    open(cx, dir, Visit::Here, Spot::FirstFile)
}

struct FirstListing {
    answer: oneshot::Receiver<Result<(), CmdError>>,
    /// The window the buffer was shown in and the buffer it showed before, for a visit to undo.
    shown: Option<(ViewId, BufferId)>,
}

async fn file_visit(
    core: &AsyncCx,
    dir: PathBuf,
    view: Option<ViewId>,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    let (buf, first) = core.update(|cx| start_file_visit(cx, &dir, view))??;
    let Some(first) = first else {
        return Ok(buf);
    };
    // No answer: the sync task ended before the listing (a step panicked, or the buffer went).
    let listed = cancellable(cancel, first.answer)
        .await
        .and_then(|answer| answer.unwrap_or(Err(CmdError::Cancelled)));
    core.update(|cx| match listed {
        Ok(()) => listed_for_visit(cx, buf, &dir, view),
        Err(err) => {
            abandon(cx.editor(), buf, first.shown);
            release_frame(cx, buf);
            Err(err)
        }
    })?
}

fn start_file_visit(
    cx: &mut Cx<'_>,
    dir: &Path,
    view: Option<ViewId>,
) -> Result<(BufferId, Option<FirstListing>), CmdError> {
    let origin = view.and_then(|view| visited_file(cx.editor(), view));
    let shown = view.and_then(|view| Some((view, cx.editor().views.get(view)?.buffer)));
    let existing = find(cx.editor(), dir);
    let buf = match existing {
        Some(buf) => {
            ned_core::project::root::revisit(cx, buf);
            session::visited(cx, buf, dir);
            buf
        }
        None => create(cx, dir.to_path_buf(), Source::Dir)?,
    };
    let spot = origin
        .and_then(|file| state(cx.editor(), buf).and_then(|d| key_in(d, &file)))
        .map(|key| Spot::Entry(Arc::from(key)));
    if let Some(view) = view {
        cx.editor().show_buffer(view, buf);
        hold_frame(cx, buf);
        if existing.is_none() {
            place_later(cx, view, buf, spot.unwrap_or(Spot::FirstFile));
        } else if let Some(spot) = spot {
            // Keep the existing point if the listing doesn't show the file.
            place(cx.editor(), view, buf, &spot);
        }
    }
    if existing.is_some() {
        return Ok((buf, None));
    }
    let (reply, answer) = oneshot::channel();
    if let Some(d) = state_mut(cx.editor(), buf) {
        d.sync.visit = Some(VisitWait { reply, failure: None });
    }
    Ok((buf, Some(FirstListing { answer, shown })))
}

/// The buffer may have moved on before the first listing finished. Skip stale visits.
fn listed_for_visit(
    cx: &mut Cx<'_>,
    buf: BufferId,
    dir: &Path,
    view: Option<ViewId>,
) -> Result<BufferId, CmdError> {
    let absolute = absolute_on_host(cx.editor(), dir);
    let d = state(cx.editor(), buf).ok_or(CmdError::Cancelled)?;
    if d.is_dir_listing() && (d.root == dir || absolute.is_some_and(|absolute| d.root == absolute)) {
        session::visited(cx, buf, dir);
        if view.is_none() {
            start_on_first_file(cx.editor(), buf);
        }
    }
    Ok(buf)
}

/// Undo only this visit. A window switched to another buffer while waiting must keep it.
fn abandon(ed: &mut Editor, buf: BufferId, shown: Option<(ViewId, BufferId)>) {
    if let Some((view, previous)) = shown
        && ed.views.get(view).is_some_and(|v| v.buffer == buf)
        && ed.buffers.get(previous).is_some()
    {
        ed.show_buffer(view, previous);
    }
    ed.kill_buffer(buf);
}

fn visited_file(ed: &Editor, view: ViewId) -> Option<PathBuf> {
    let shown = ed.views.get(view)?.buffer;
    ed.buffers.get(shown)?.file.as_ref().map(|f| f.path.clone())
}

fn start_on_first_file(ed: &mut Editor, buf: BufferId) {
    let Some(at) = spot_item(ed, buf, &Spot::FirstFile).and_then(|key| name_start(ed, buf, key)) else {
        return;
    };
    if let Some(b) = ed.buffers.get_mut(buf)
        && b.last_sels.is_none()
    {
        b.last_sels = Some(SelectionSet::new(at));
    }
}

/// Omitted and narrowed-out entries keep their `*` marks but are excluded here.
pub fn marked(ed: &Editor, buf: BufferId) -> Vec<PathBuf> {
    crate::marks::marked_in(ed, buf, crate::marks::MARKED)
        .iter()
        .map(|e| e.path.clone())
        .collect()
}

/// Wait for the refresh to finish. A failed read can leave the old listing in place.
pub async fn refresh(core: &AsyncCx, buf: BufferId) -> CmdResult {
    let waiting = core.update(|cx| {
        let rx = relist(cx.editor(), buf);
        kick(cx, buf);
        rx
    })?;
    match waiting {
        Some(rx) => rx.await.map_err(|_| CmdError::Cancelled),
        None => Err(not_listing()),
    }
}

struct ListingProvider;

impl BufferProvider for ListingProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move {
            let wait = cx.update(|cx| {
                let d = state_mut(cx.editor(), buf).ok_or_else(not_listing)?;
                // The watch already queued the changed directories or entries before deferring.
                let pending = !d.sync.relist.is_empty() || d.sync.rendered < d.sync.wanted || d.sync.running;
                if why != Refresh::Watch || !pending {
                    d.sync.want(Relist::Full);
                }
                let wait = d.sync.wait();
                if why == Refresh::User {
                    d.filter = None;
                    d.revealed = None;
                    ned_core::project::root::revisit(cx, buf);
                }
                kick(cx, buf);
                Ok::<_, CmdError>(wait)
            })??;
            wait.await.map_err(|_| CmdError::Cancelled)
        })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("dir: the directory's listing")
    }
}

struct ListingBehavior;

impl ListBehavior for ListingBehavior {
    fn visit(
        &self,
        core: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            let tag = core
                .read(|r| tag_of(r.editor(), buf, item))?
                .ok_or_else(|| CmdError::user("No file on this line"))?;
            if !tag.entry.is_dir {
                return preview::visit_file(&core, tag.entry.path.clone(), how).await;
            }
            if how == Visit::Here
                && !tag.entry.is_dots()
                && core.read(|r| state(r.editor(), buf).is_some_and(|d| d.side))?
            {
                return crate::subtree::toggle_dir(&core, buf, &tag.entry).await;
            }
            core.update(|cx| visit_dir(cx, buf, &tag.entry, how))?
        })
    }

    fn up(&self, core: AsyncCx, buf: BufferId) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move { core.update(|cx| up(cx, buf))? })
    }

    fn landing(&self, ed: &Editor, buf: BufferId, item: ItemKey) -> Option<Pos> {
        name_start(ed, buf, item)
    }

    fn line_moves(&self) -> bool {
        true
    }

    fn click_follows_link(&self) -> bool {
        true
    }

    fn editable(&self) -> Option<Rc<dyn list::EditTarget>> {
        Some(crate::edit::target())
    }
}

struct ListingVisitor;

impl DirVisitor for ListingVisitor {
    fn lists(&self, path: &Path, len: u64) -> bool {
        ned_core::files::local_gpg(path)
            || crate::archive::Format::of(path).is_some()
            || len >= ned_core::files::visit::MAX_TEXT_BYTES
    }

    fn visit(
        &self,
        core: AsyncCx,
        dir: PathBuf,
        view: Option<ViewId>,
        cancel: CancelToken,
    ) -> LocalBoxFuture<'static, Result<BufferId, CmdError>> {
        Box::pin(async move { file_visit(&core, dir, view, &cancel).await })
    }

    fn visit_file(
        &self,
        core: AsyncCx,
        file: PathBuf,
        view: Option<ViewId>,
    ) -> LocalBoxFuture<'static, Result<BufferId, CmdError>> {
        if ned_core::files::local_gpg(&file) {
            return Box::pin(async move { crate::gpg::open(&core, &file).await });
        }
        Box::pin(async move { crate::archive::visit_listed(&core, &file, view).await })
    }
}

fn visit_dir(cx: &mut Cx<'_>, buf: BufferId, entry: &Entry, how: Visit) -> CmdResult {
    match (how, &*entry.key) {
        (Visit::Here, ".") => {
            relist(cx.editor(), buf);
            kick(cx, buf);
            Ok(())
        }
        (Visit::Here, "..") => up(cx, buf),
        (Visit::Here, _) => {
            let view = list::target::selected_window(cx.editor())
                .ok_or_else(|| CmdError::user("No window to show it in"))?;
            navigate(cx, view, buf, entry.path.clone(), Spot::FirstFile)
        }
        (how, _) => open(cx, entry.path.clone(), how, Spot::FirstFile).map(drop),
    }
}

fn up(cx: &mut Cx<'_>, buf: BufferId) -> CmdResult {
    let d = state(cx.editor(), buf).ok_or_else(not_listing)?;
    let (dir, spot) = match &d.source {
        Source::Files { .. } => (d.root.clone(), Spot::FirstFile),
        Source::Dir => {
            // A remote listing's walk stays on its host, where `Path::parent` would reach this machine's `/`.
            let parent = ned_platform::fs::ssh::parent(&d.root)
                .ok_or_else(|| CmdError::user("No parent directory"))?;
            let key = d.root.file_name().map(listing::key_of).unwrap_or_default();
            (parent, Spot::Entry(Arc::from(key)))
        }
    };
    let view = list::target::selected_window(cx.editor())
        .filter(|v| cx.editor().views.get(*v).is_some_and(|v| v.buffer == buf))
        .ok_or_else(|| CmdError::user("No window shows this listing"))?;
    navigate(cx, view, buf, dir, spot)
}

fn open_command(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let dir = match args.0.first() {
            Some(ArgValue::Path(p)) => p.clone(),
            Some(ArgValue::Text(t)) => PathBuf::from(&**t),
            _ => {
                let spec = ArgSpec::File {
                    prompt: Arc::from("Directory: "),
                    must_exist: true,
                    dir_only: true,
                };
                match ask(&core, Asker::of(&inv), &spec, None).await? {
                    ArgValue::Path(p) => p,
                    ArgValue::Text(t) => PathBuf::from(&*t),
                    _ => return Err(CmdError::user("No directory given")),
                }
            }
        };
        let dir = ned_core::project::root::normalize(&dir);
        core.update(|cx| open(cx, dir, Visit::Here, Spot::FirstFile).map(drop))?
    })
}

fn up_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (buf, _) = here(cx, &inv)?;
            up(cx, buf)
        })?
    })
}

ned_core::declare_options! {
    /// Move point to the newest entry when `\<dir>\[dir.sort]` sorts by date.
    /// Skip `.` and `..`. When off, point stays on its entry, just as when sorting by name.
    pub DATE_SORT_TO_NEWEST: bool = "dir.date_sort_to_newest", default true, scopes GLOBAL,
        flags PERSIST, example false;
    /// Show `.` and `..` in directory listings.
    /// Off by default. The change takes effect on the next listing.
    /// Use `\<list>\[list.refresh]` to refresh it. `\<dir>\[dir.up]` visits the parent either way.
    pub DOT_ENTRIES: bool = "dir.dot_entries", default false, scopes GLOBAL, flags PERSIST,
        example true;
    /// Reuse the listing buffer when visiting another directory.
    /// When on, `\<dir>\[list.visit]` and `\[dir.up]` reuse this buffer or switch to an existing
    /// listing and kill this one. This listing stays open if another window shows it, if you are
    /// editing names, or if you visit in another window with `\<dir>\[list.visit_other]`.
    /// Off by default in every scheme. Each listing then stays open until killed, so `\[dir.jump_dwim]`
    /// offers the directories visited and `\[buffer.previous]` and `\[buffer.next]` cycle through them.
    /// `\[buffer.switch]` hides listings by default (`buffers.visibility`).
    /// To enable it in `init.lua`, set `ned.opt.dir.reuse_buffer = true`.
    pub REUSE_BUFFER: bool = "dir.reuse_buffer", default false, scopes GLOBAL, flags PERSIST,
        example true;
    /// Show file, directory and mark counts in directory headers, plus free space when `dir.free_space` is on.
    /// Off by default, so the header shows just the directory.
    pub HEADER_DETAILS: bool = "dir.header_details", default false, scopes GLOBAL, flags PERSIST,
        example true, apply header_changed;
    /// Show available disk space in the directory header when `dir.header_details` is on. Off by default.
    pub FREE_SPACE_SHOWN: bool = "dir.free_space", default false, scopes GLOBAL, flags PERSIST,
        example true, apply header_changed;
}

fn sort_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (buf, _) = here(cx, &inv)?;
            if inv.prefix.is_given() {
                return Err(CmdError::user(
                    "Editing the ls switches is not supported; s toggles the order",
                ));
            }
            let ed = cx.editor();
            let to_newest = opt(ed, DATE_SORT_TO_NEWEST, buf, inv.view);
            let d = state_mut(ed, buf).ok_or_else(not_listing)?;
            d.sort = match d.sort {
                Sort::Name => Sort::Date,
                Sort::Date => Sort::Name,
            };
            let by_date = d.sort == Sort::Date;
            ed.message(format!("Sorted by {}", if by_date { "date" } else { "name" }));
            if by_date && to_newest {
                place_after_render(ed, inv.view, buf, Spot::FirstFile);
            }
            resort(cx, buf);
            hold_frame(cx, buf);
            Ok(())
        })?
    })
}

fn goto_file(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| here(cx, &inv).map(drop))??;
        let spec = ArgSpec::File {
            prompt: Arc::from("Goto file: "),
            must_exist: false,
            dir_only: false,
        };
        let path = match ask(&core, Asker::of(&inv), &spec, None).await? {
            ArgValue::Path(p) => p,
            ArgValue::Text(t) => PathBuf::from(&*t),
            _ => return Err(CmdError::user("No file given")),
        };
        core.update(|cx| {
            let ed = cx.editor();
            let found = entries(ed, inv.buffer)
                .into_iter()
                .find(|(_, _, tag)| tag.entry.path == path)
                .map(|(key, _, _)| key)
                .ok_or_else(|| {
                    CmdError::user(format!("File not found: {}", ned_platform::path::shown(&path)))
                })?;
            goto_name(ed, inv.view, inv.buffer, found);
            Ok(())
        })?
    })
}

fn dirline(core: AsyncCx, inv: Invocation, forward: bool) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (buf, at) = here(cx, &inv)?;
            let ed = cx.editor();
            let items = &ed.buffers.get(buf).ok_or_else(not_listing)?.items;
            let dir = |_: ItemKey, item: &Item| {
                item.payload
                    .as_ref()
                    .and_then(|p| p.downcast_ref::<Tag>())
                    .is_some_and(|t| t.entry.is_dir)
            };
            let found = match (items.at(at), forward) {
                (Some(here), true) => items.following(here, dir),
                (Some(here), false) => items.preceding(here, dir),
                (None, true) => items.next_after(at, dir),
                (None, false) => items.prev_before(at, dir),
            };
            let key = found.ok_or_else(|| CmdError::user("No more directory lines"))?;
            goto_name(ed, inv.view, buf, key);
            Ok(())
        })?
    })
}

fn next_dirline(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    dirline(core, inv, true)
}

fn prev_dirline(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    dirline(core, inv, false)
}

pub(crate) type AsyncHandler = fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>;

pub(crate) fn define(
    reg: &mut Registrar<'_>,
    place: StaticPlace,
    commands: &[(&str, &str, AsyncHandler)],
) -> Result<(), RegisterError> {
    for (name, doc, run) in commands {
        let mut def = CommandDef::at(place, name, doc, Handler::Async(*run));
        // The listing and its menus share a cursor. Global commands such as Stop stay available.
        if !matches!(place, StaticPlace::Anywhere) {
            def.flags.insert(CmdFlags::LIST_ROWS);
        }
        reg.command(def)?;
    }
    Ok(())
}

pub(crate) fn truncated(reg: &mut Registrar<'_>) -> Vec<(ned_base::OptionId, Value)> {
    let name = ned_core::view::view::TRUNCATE_LINES.name;
    reg.editor()
        .reg
        .options
        .id(name)
        .map(|id| (id, Value::Bool(true)))
        .into_iter()
        .collect()
}

fn install_faces(reg: &mut Registrar<'_>) {
    let narrow = ["accent", "magenta", "green", "yellow"];
    let faces = Faces {
        header: reg.face("dir-header", palette_face(Some("accent"), None)),
        directory: reg.face("dir-directory", palette_face(Some("accent"), None)),
        symlink: reg.face("dir-symlink", palette_face(Some("magenta"), None)),
        broken: reg.face("dir-broken-symlink", palette_face(Some("red"), None)),
        mark: reg.face("dir-mark", palette_face(Some("cyan"), None)),
        marked: reg.face("dir-marked", palette_face(Some("yellow"), None)),
        flagged: reg.face("dir-flagged", palette_face(Some("red"), None)),
        narrow: std::array::from_fn(|i| {
            reg.face(
                &format!("dir-narrow-match-{i}"),
                FaceSpec {
                    weight: Some(Weight(700)),
                    ..palette_face(Some(narrow[i]), None)
                },
            )
        }),
    };
    reg.extension(faces);
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    install_faces(reg);
    look::install(reg)?;
    ned_core::decor::namespace(reg.editor(), FREE_SPACE);
    let list_mode = ned_core::mode::named(reg.editor(), "list")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the list mode is not defined")))?;
    let owner = reg.unit();
    let options = truncated(reg);
    let mode: ModeId = reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(DIR_MODE),
        kind: ModeKind::Major,
        parent: Some(list_mode),
        extra_parents: SmallVec::new(),
        lighter: None,
        keymap: KeymapId(0),
        options,
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: Some(Callback::Rust(Rc::new(collapse::enable))),
        teardown: Some(Callback::Rust(Rc::new(collapse::disable))),
        globalize: None,
        owner,
        doc: Arc::from(
            "By default, list directories first and show dotfiles. \
             The detail columns show file type, size and modification date, plus Unix permissions, \
             owner and group or Windows attributes. Use \\<dir>\\[list.edit_toggle] to edit names, link \
             targets and Unix permissions. Clearing a name flags the entry for deletion on commit.",
        ),
    })?;
    list::define_behavior(reg, mode, Rc::new(ListingBehavior));
    reg.dir_visitor(Rc::new(ListingVisitor));
    define(
        reg,
        StaticPlace::Anywhere,
        &[("dir.open", "Read a directory and list it.", open_command)],
    )?;
    define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.up",
                "In a directory listing (`dir.open`): list the parent directory, point on this one.",
                up_command,
            ),
            (
                "dir.sort",
                "Switch between name order with directories first and modification date with the newest \
                 entry first. By default, sorting by date moves point to the newest entry.",
                sort_command,
            ),
            (
                "dir.goto_file",
                "In a directory listing (`dir.open`): read a file name and move to its line.",
                goto_file,
            ),
            (
                "dir.next_dirline",
                "In a directory listing (`dir.open`): move to the next directory line.",
                next_dirline,
            ),
            (
                "dir.prev_dirline",
                "In a directory listing (`dir.open`): move to the previous directory line.",
                prev_dirline,
            ),
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_moves_follow_the_first_affected_ancestor_in_execution_order() {
        let steps = [
            ("a", "tmp"),
            ("b", "a"),
            ("tmp", "b"),
            ("b/x", "b/y"),
            ("old", "new"),
        ]
        .map(|(from, to)| (PathBuf::from(from), PathBuf::from(to)));
        let moves = MoveIndex::new(&steps);
        assert_eq!(fate(Path::new("old"), &moves), Fate::Moved("new".into()));
        assert_eq!(fate(Path::new("new"), &moves), Fate::Replaced);
        assert_eq!(
            fate(Path::new("a/x"), &moves),
            Fate::Moved(Path::new("b").join("y"))
        );
        assert_eq!(fate(Path::new("a/y"), &moves), Fate::Replaced);
        assert_eq!(
            fate(Path::new("b/x"), &moves),
            Fate::Moved(Path::new("a").join("x"))
        );
    }

    // Use the directory mode registered by the harness so its commands see the same buffer state.
    fn open_listing(h: &mut ned_app::headless::Harness, root: &Path) -> BufferId {
        let open = format!("ned.dir.open({:?})", root.to_string_lossy());
        h.run("dir.open", move |core| async move {
            ned_lua::Vm::of(&core)
                .unwrap()
                .eval(&core, "test.lua", &open)
                .map(drop)
        })
        .unwrap()
        .unwrap();
        h.settle();
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
            ed.views.get(view).unwrap().buffer
        })
    }

    #[test]
    fn an_inaccessible_search_hit_does_not_discard_the_batch_or_its_paths() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("hits/good", "ok").unwrap();
        h.fixture().write("hits/blocked", "a file").unwrap();
        let root = h.path("hits");
        let buf = h
            .update(|cx| {
                create(
                    cx,
                    root,
                    Source::Files {
                        title: "hits".into(),
                        files: FileSet::Paths(Arc::default()),
                        search: None,
                        header: None,
                    },
                )
            })
            .unwrap();
        h.settle();
        h.update(|cx| {
            let hits = vec!["good".into(), "blocked/child".into()];
            let _ = add_search_files(cx, buf, SearchProgress::Searching(hits, CancelToken::detached()));
        });
        h.settle();
        assert!(h.update(|cx| state(cx.editor(), buf).unwrap().tree.get("good").is_some()));
        ned_platform::fs::ops::rename(&h.path("hits/blocked"), &h.path("aside")).unwrap();
        h.fixture().write("hits/blocked/child", "now accessible").unwrap();
        h.update(|cx| {
            let _ = relist(cx.editor(), buf);
            kick(cx, buf);
        });
        h.settle();
        assert!(h.update(|cx| {
            state(cx.editor(), buf)
                .unwrap()
                .tree
                .get("blocked/child")
                .is_some()
        }));
    }

    #[test]
    fn a_read_started_before_a_move_keeps_the_mark_at_its_new_key() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("dir/before", "").unwrap();
        let root = h.path("dir");
        // The harness links a separate build of ned-dir, so its commands use a different DirState.
        let buf = h.update(|cx| create(cx, root.clone(), Source::Dir)).unwrap();
        h.settle();
        let spec = h.update(|cx| {
            let d = state_mut(cx.editor(), buf).unwrap();
            let key = d.tree.get("before").unwrap().key.clone();
            assert!(d.set_mark(&key, Some(crate::marks::MARKED)));
            d.sync
                .want(Relist::Directories(vec![(Arc::from(""), root.clone())]));
            let Some(Step::List(spec)) = next_step(cx, buf) else {
                panic!("expected a directory read");
            };
            spec
        });
        let old = Listing::Full {
            tree: (*spec.tree).clone(),
            paths: None,
            file_error: None,
            errors: Vec::new(),
        };
        let from = root.join("before");
        let to = root.join("after");
        ned_platform::fs::ops::rename(&from, &to).unwrap();
        h.update(|cx| {
            assert!(
                follow_moves(
                    cx,
                    &MoveIndex::new(&[(from.clone(), to.clone())]),
                    &MoveVisits::default()
                )
                .is_empty()
            );
            refresh_dirs(cx, &[root], &[from, to]);
            install_listing(cx, buf, spec, Ok(old));
        });
        h.settle();
        h.update(|cx| {
            let d = state(cx.editor(), buf).unwrap();
            assert!(d.tree.get("before").is_none());
            assert!(d.tree.get("after").is_some());
            assert_eq!(d.mark("after"), Some(crate::marks::MARKED));
        });
    }

    /// Drop the wait for a name swap between two batches of guard removal.
    #[test]
    fn dropping_the_wait_after_a_name_swap_does_not_swap_the_files_back() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        // A name and a gap per file, even in listings without permission fields.
        for i in 0..2500 {
            h.fixture()
                .write(&format!("many/f{i:04}"), &i.to_string())
                .unwrap();
        }
        let root = h.path("many");
        let buf = open_listing(&mut h, &root);
        h.keys("C-x C-q").settle();
        let (ready, paused) = oneshot::channel();
        let (resume, wait) = oneshot::channel();
        let (first, last) = h.update(|cx| {
            let ed = cx.editor();
            let fields = list::editable::field_ranges(ed, buf);
            let buffer = ed.buffers.get_mut(buf).unwrap();
            buffer.ext.insert(list::editable::PauseGuardRemoval(ready, wait));
            let gaps: Vec<_> = fields
                .iter()
                .filter_map(|r| r.start.checked_sub(1))
                .filter(|&p| buffer.spans().at(p).and_then(|s| s.read_only) == Some(true))
                .collect();
            assert!(gaps.len() > 2048);
            let text = buffer.text();
            let text = text.slice(0..text.len()).to_string();
            for (from, to) in [("f0000", "f0001"), ("f0001", "f0000")] {
                let at = text.find(from).unwrap();
                cx.edit(buf).unwrap().replace(at..at + from.len(), to).unwrap();
            }
            (gaps[0], *gaps.last().unwrap())
        });
        let again = h
            .run("commit", move |core| async move {
                let mut commit = Box::pin(list::editable::commit(&core, buf));
                tokio::select! {
                    result = &mut commit => panic!("commit ended before the second batch: {result:?}"),
                    result = paused => result.unwrap(),
                }
                core.read(|r| {
                    let ed = r.editor();
                    let buffer = ed.buffers.get(buf).unwrap();
                    let guarded = |p| buffer.spans().at(p).and_then(|s| s.read_only) == Some(true);
                    assert!(list::editable::is_editing(ed, buf));
                    assert!(!guarded(first));
                    assert!(guarded(last));
                })
                .unwrap();
                drop(commit);
                list::editable::commit(&core, buf).await
            })
            .expect("ended");
        resume.send(()).unwrap();
        h.settle();
        assert!(again.is_err(), "{again:?}");
        h.update(|cx| {
            let ed = cx.editor();
            assert!(!list::editable::is_editing(ed, buf));
            ed.flush(buf);
            let list = ed.buffers.get(buf).unwrap();
            assert!(list.flags.contains(BufferFlags::READ_ONLY));
            let text = list.text().slice(0..list.text().len()).to_string();
            assert_eq!(text.matches("f0000").count(), 1);
            assert_eq!(text.matches("f0001").count(), 1);
        });
        let read = |name: &str| h.fixture().read(&format!("many/{name}"));
        assert_eq!(
            (read("f0000"), read("f0001")),
            (Some("1".into()), Some("0".into()))
        );
    }
}
