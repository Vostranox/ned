// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! File operations run serially in a background queue. `dir.create_file` bypasses it.
//! Deletion and trash apply only to the entries identified before confirmation.

use std::cell::OnceCell;
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures_util::future::{LocalBoxFuture, select};
use ned_base::{BufferId, CancelToken, Prio, TimerId, ViewId};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::args::cancellable;
use ned_core::command::{ArgSpec, ArgValue, Args, CmdResult, Invocation, StaticPlace};
use ned_core::edit::{Caps, Origin};
use ned_core::files::relative_path;
pub(crate) use ned_core::files::visit::moves::{Conflict, conflict};
use ned_core::files::visit::moves::{MoveVisits, differs_in_case, same_entry};
use ned_core::keymap::describe::KeyNames;
use ned_core::list::Visit;
use ned_core::option::opt;
use ned_core::prompt::choice::{self, QUESTION_MAP};
use ned_core::prompt::{Asker, KeyAnswer, ask, ask_file_in, read_choice};
use ned_core::redisplay::modeline::{Activity, WorkerActivity, set_activity};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::waits::EntryGuard;
use ned_core::runtime::{PendingMenuInput, TaskScope, Timers};
use ned_core::value::{Callback, Value};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_platform::fs::ops::{HAS_TOUCH, SYMLINK_HELP, SymlinkPrivilege};
use ned_platform::fs::{
    CopyOpts, DirEntry, EntryId, FileId, FileKind, FileType, REPLACED, Revision, Stat, Vfs,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use tokio::sync::oneshot;

use crate::attrs::{self, Tools};
use crate::buffer::{self, Source, Spot, expand, here, refresh_dirs};
use crate::compress;
use crate::edit::{Batch, Rename};
use crate::listing::Entry;
use crate::marks::{self, FLAGGED};

pub const LOG_BUFFER: &str = "Directory operations";

const LOG_KIND: &str = "log";

const PROGRESS_EVERY: Duration = Duration::from_millis(100);

/// Show the current file or bunch only when it takes long enough to read its name.
const SHOW_NAME_AFTER: Duration = Duration::from_secs(1);

/// Only completed operations count toward this limit.
const LOG_MAX: usize = 100;

/// Attempts to find a spare name for a rename or replacement link.
pub(crate) const TEMPORARY_NAMES: u32 = 1000;

/// A slow remote repaint must not delay the next operation indefinitely.
const PAINT_WAIT: Duration = Duration::from_secs(2);

/// A stopped job can briefly keep the directory in use.
const IN_USE_PAUSE: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Copy,
    Move,
    Delete,
    Mkdir,
    Symlink,
    RelativeSymlink,
    Hardlink,
    Chmod,
    Chgrp,
    Chown,
    Touch,
    Trash,
    Compress,
    /// Run the archive command in `from`, writing to `to`.
    Archive,
}

impl Kind {
    pub fn verb(self) -> &'static str {
        match self {
            Kind::Copy => "Copy",
            Kind::Move => "Move",
            Kind::Delete => "Delete",
            Kind::Mkdir => "Create",
            Kind::Symlink => "Symlink",
            Kind::RelativeSymlink => "Relative symlink",
            Kind::Hardlink => "Hardlink",
            Kind::Chmod => "Chmod",
            Kind::Chgrp => "Chgrp",
            Kind::Chown => "Chown",
            Kind::Touch => "Touch",
            Kind::Trash => "Trash",
            Kind::Compress => "Compress",
            Kind::Archive => "Archive",
        }
    }

    fn done(self) -> &'static str {
        match self {
            Kind::Copy => "Copied",
            Kind::Move => "Moved",
            Kind::Delete => "Deleted",
            Kind::Mkdir => "Created",
            Kind::Symlink | Kind::RelativeSymlink => "Symlinked",
            Kind::Hardlink => "Hardlinked",
            Kind::Chmod => "Changed the mode of",
            Kind::Chgrp => "Changed the group of",
            Kind::Chown => "Changed the owner of",
            Kind::Touch => "Touched",
            Kind::Trash => "Trashed",
            Kind::Compress => "Compressed or uncompressed",
            Kind::Archive => "Archived into",
        }
    }

    fn makes_target(self) -> bool {
        matches!(
            self,
            Kind::Copy | Kind::Move | Kind::Symlink | Kind::RelativeSymlink | Kind::Hardlink | Kind::Archive
        )
    }

    fn removes(self) -> bool {
        self == Kind::Move || self.deletes()
    }

    fn deletes(self) -> bool {
        matches!(self, Kind::Delete | Kind::Trash)
    }

    fn is_windows_symlink(self) -> bool {
        ned_platform::RUNNING_ON_WINDOWS && matches!(self, Kind::Symlink | Kind::RelativeSymlink)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub from: PathBuf,
    pub to: Option<PathBuf>,
}

/// A file can be rewritten in place without changing its identity, length or mtime.
pub type Seen = Result<(EntryId, Option<SystemTime>), String>;

/// Check the listing against the same identities the queue will use after confirmation.
async fn look_up(vfs: &dyn Vfs, files: &[Arc<Entry>]) -> io::Result<Vec<Seen>> {
    let ids = vfs
        .entry_ids(files.iter().map(|file| file.path.clone()).collect())
        .await?;
    let regular =
        |file: &Entry| file.ls.kind == FileType::Regular && !ned_platform::fs::ssh::is_remote(&file.path);
    let paths: Vec<_> = files
        .iter()
        .filter(|f| regular(f))
        .map(|f| f.path.clone())
        .collect();
    let mut stamps = if paths.is_empty() {
        Vec::new()
    } else {
        vfs.lstat_many_checked(paths).await?
    }
    .into_iter();
    let seen = files.iter().zip(ids).map(|(file, id)| {
        let stat = regular(file).then(|| stamps.next());
        let shown = match file.ls.kind {
            FileType::Regular => FileKind::File,
            FileType::Dir => FileKind::Dir,
            FileType::Symlink => FileKind::Symlink,
            _ => FileKind::Other,
        };
        let id = id.map_err(|err| ned_core::files::io_reason(&err))?;
        let (place, time) = id.listed_identity();
        if id.kind() != shown || !file.same_identity(place, time) {
            return Err(REPLACED.to_owned());
        }
        let changed = if let Some(stat) = stat {
            let stat = stat
                .ok_or_else(|| REPLACED.to_owned())?
                .map_err(|err| ned_core::files::io_reason(&err))?;
            if stat.kind != shown || place.zip(stat.id).is_some_and(|(a, b)| a != b) {
                return Err(REPLACED.to_owned());
            }
            stat.entry_time
        } else {
            None
        };
        Ok((id, changed))
    });
    Ok(seen.collect())
}

#[derive(Clone, Debug)]
pub struct Op {
    pub kind: Kind,
    pub items: Vec<Item>,
    pub overwrite: bool,
    /// Refresh the listing's current root when the operation ends.
    pub origin: Option<BufferId>,
    pub view: Option<ViewId>,
    pub marker: Option<char>,
    /// Source marks in item order for a yank, by buffer and key.
    pub unmark: Vec<Vec<(BufferId, Arc<str>)>>,
    pub label: String,
    /// Replaces the summary only on complete success.
    pub message: Option<String>,
    /// Mode, group, owner or timestamp shared by all items.
    pub arg: Option<Arc<str>>,
    pub compression: Option<compress::Plan>,
    /// Listed sources in item order, retained through prompts and queue waits.
    pub sources: Vec<Arc<Entry>>,
    /// Entries accepted for a regexp rename, in item order. They can trade names.
    pub renames: Vec<Arc<Entry>>,
    /// Identities approved for deletion or trash, in item order. Skip missing or replaced entries.
    pub seen: Vec<Seen>,
    /// Try the next duplicate name on conflict without asking.
    pub duplicates: bool,
}

impl Op {
    pub fn new(kind: Kind, items: Vec<Item>, origin: Option<BufferId>, label: String) -> Op {
        Op {
            kind,
            items,
            overwrite: false,
            origin,
            view: None,
            marker: None,
            unmark: Vec::new(),
            label,
            message: None,
            arg: None,
            compression: None,
            sources: Vec::new(),
            renames: Vec::new(),
            seen: Vec::new(),
            duplicates: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The indices of the items done.
    pub done: Vec<usize>,
    /// Successful copies that left newly appended bytes at the source.
    pub grew: Vec<usize>,
    pub junctions: usize,
    pub skipped: usize,
    pub kept_members: usize,
    /// Archives counted as done even though the user declined some members.
    pub partial_unpacks: Vec<usize>,
    pub failed: Vec<(PathBuf, String)>,
    pub notes: Vec<String>,
    pub stopped: bool,
    /// A stopped copy or move left a new or partly merged destination.
    pub incomplete: Option<PathBuf>,
    /// Moves in execution order, including temporary names.
    pub moves: Vec<(PathBuf, PathBuf)>,
    /// Directory copies that may have replaced children before stopping or failing.
    pub partial_merges: Vec<PathBuf>,
}

impl Outcome {
    fn complete(&self) -> bool {
        self.failed.is_empty() && !self.stopped && self.skipped == 0 && self.kept_members == 0
    }
}

struct Queued {
    id: u64,
    op: Op,
    point: Option<buffer::OpPoint>,
    cancel: CancelToken,
    writing: oneshot::Receiver<()>,
}

struct DeleteRequest {
    files: Vec<Arc<Entry>>,
    blocked_by: OnceCell<String>,
}

struct Write {
    id: u64,
    label: String,
    cancel: CancelToken,
    done: oneshot::Sender<()>,
}

struct LogLine {
    id: u64,
    label: String,
    state: String,
    details: Vec<String>,
}

struct Running {
    id: u64,
    kind: Kind,
    /// The first path and number of files in the current run.
    current: Option<(PathBuf, usize)>,
    /// While this timer is pending, the mode line shows only the count.
    reveal: Option<TimerId>,
    next_update: Option<Instant>,
    trailing: Option<TimerId>,
    cancel: CancelToken,
    done: usize,
    total: usize,
}

impl Running {
    fn cancel_timers(&mut self, timers: &mut Timers) {
        for timer in [self.reveal.take(), self.trailing.take()].into_iter().flatten() {
            timers.cancel(timer);
        }
    }
}

#[derive(Default)]
struct Queue {
    next: u64,
    writes: Vec<Write>,
    checking: Vec<Weak<DeleteRequest>>,
    waiting: VecDeque<Queued>,
    running: Option<Running>,
    runner: bool,
    log: VecDeque<LogLine>,
    /// The last result still displayed, keyed by operation so an old timer cannot clear a new result.
    result: Option<(u64, Activity)>,
}

impl Queue {
    fn has_pending_deletions(&self) -> bool {
        !self.checking.is_empty() || self.waiting.iter().any(|job| job.op.kind.deletes())
    }

    /// Cancelled deletions can sit between still-queued jobs in the log.
    fn trim_log(&mut self, finished: bool) {
        let running = self.running.as_ref().map(|r| r.id);
        let keep = LOG_MAX + self.waiting.len() + usize::from(running.is_some() && !finished);
        let mut at = 0;
        while self.log.len() > keep {
            let id = self.log[at].id;
            if Some(id) == running || self.waiting.binary_search_by_key(&id, |job| job.id).is_ok() {
                at += 1;
            } else {
                self.log.remove(at);
            }
        }
    }
}

/// Moving or removing a parent first would invalidate its children's paths.
fn children_first(op: &mut Op) {
    if !op.kind.removes() || !op.renames.is_empty() {
        return;
    }
    let mut before: FxHashSet<&Path> = FxHashSet::default();
    let nested = op.items.iter().any(|item| {
        before.insert(&item.from);
        item.from.ancestors().skip(1).any(|dir| before.contains(dir))
    });
    if !nested {
        return;
    }
    let mut order: Vec<usize> = (0..op.items.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(op.items[i].from.components().count()));
    op.items = order.iter().map(|&i| op.items[i].clone()).collect();
    if !op.sources.is_empty() {
        op.sources = order.iter().map(|&i| op.sources[i].clone()).collect();
    }
    if !op.unmark.is_empty() {
        op.unmark = order
            .iter()
            .map(|&i| op.unmark.get(i).cloned().unwrap_or_default())
            .collect();
    }
    if !op.seen.is_empty() {
        op.seen = order
            .iter()
            .map(|&i| seen(op, i).cloned().map_err(|err| err.to_string()))
            .collect();
    }
}

/// Keep the receiver until the worker has finished cleanup. Edited listings and archive
/// extractions write outside the serial queue but share its exit question and deadline.
pub(crate) fn track(ed: &mut Editor, label: String, cancel: &CancelToken) -> (u64, oneshot::Receiver<()>) {
    if ed.ending() {
        cancel.cancel();
    }
    let q = ed.ext.get_or_default::<Queue>();
    q.writes.retain(|w| !w.done.is_closed());
    q.next += 1;
    let (done, writing) = oneshot::channel();
    q.writes.push(Write {
        id: q.next,
        label,
        cancel: cancel.clone(),
        done,
    });
    (q.next, writing)
}

pub fn pending(ed: &Editor) -> Vec<(u64, String)> {
    let Some(q) = ed.ext.get::<Queue>() else {
        return Vec::new();
    };
    q.writes
        .iter()
        .filter(|w| !w.done.is_closed())
        .map(|w| (w.id, w.label.clone()))
        .collect()
}

/// Signal every worker at the exit decision. Feature shutdown waits for cleanup later.
pub fn cancel_writes(ed: &Editor) {
    let Some(q) = ed.ext.get::<Queue>() else { return };
    for write in &q.writes {
        if !write.done.is_closed() {
            write.cancel.cancel();
        }
    }
}

pub(crate) fn shutdown(cx: &mut Cx<'_>) -> LocalBoxFuture<'static, ()> {
    cancel_all(cx);
    cancel_writes(cx.editor());
    let writes = std::mem::take(&mut cx.editor().ext.get_or_default::<Queue>().writes);
    Box::pin(async move {
        for mut write in writes {
            write.done.closed().await;
        }
    })
}

pub fn enqueue(cx: &mut Cx<'_>, mut op: Op) -> u64 {
    children_first(&mut op);
    let point = op
        .view
        .zip(op.origin)
        .and_then(|(view, buf)| buffer::OpPoint::capture(cx.editor(), view, buf));
    let cancel = CancelToken::detached();
    let (id, writing) = track(cx.editor(), op.label.clone(), &cancel);
    let q = cx.editor().ext.get_or_default::<Queue>();
    q.log.push_back(LogLine {
        id,
        label: op.label.clone(),
        state: "queued".to_owned(),
        details: Vec::new(),
    });
    q.waiting.push_back(Queued {
        id,
        op,
        point,
        cancel,
        writing,
    });
    let start = !q.runner;
    q.runner = true;
    if start {
        cx.spawn(TaskScope::Detached, "dir.ops", |core| Box::pin(runner(core)));
    }
    indicate(cx.editor());
    show_log(cx);
    id
}

const ACTIVITY: &str = "dir.ops";

/// Use the listing's spelling in questions and messages, even for names containing newlines.
fn display_path(path: &Path) -> String {
    let shown = ned_platform::path::shown(path);
    let mut name = String::with_capacity(shown.len());
    crate::listing_format::push_name(&mut name, &shown);
    name
}

fn display_name(path: &Path) -> String {
    display_path(path.file_name().map_or(path, Path::new))
}

/// Leave room for the rest of the mode line.
fn short_name(path: &Path) -> String {
    const CELLS: usize = 24;
    let mut name = display_name(path);
    if unicode_width::UnicodeWidthStr::width(name.as_str()) > CELLS {
        let mut width = 0;
        for (i, c) in name.char_indices() {
            width += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if width >= CELLS {
                name.truncate(i);
                name.push('…');
                break;
            }
        }
    }
    name
}

/// Brackets distinguish other files in this run from the queued operations after it.
fn step_name(first: String, count: usize) -> String {
    if count > 1 {
        format!("[{first} +{}]", count - 1)
    } else {
        first
    }
}

fn indicator(q: &Queue) -> Option<(Activity, Option<String>)> {
    let mut compact = None;
    let queued = match q.waiting.len() {
        0 => String::new(),
        n => format!(" +{n}"),
    };
    let text = match &q.running {
        Some(r) if r.cancel.is_cancelled() => {
            format!("Stopping {} {}/{}{queued}", r.kind.verb(), r.done, r.total)
        }
        Some(r) => {
            let mut text = format!("{} {}/{}", r.kind.verb(), r.done, r.total);
            if r.reveal.is_none()
                && let Some((path, count)) = &r.current
            {
                compact = Some(format!("{text}{queued}"));
                text.push(' ');
                text.push_str(&step_name(short_name(path), *count));
            }
            text.push_str(&queued);
            text
        }
        None if !q.waiting.is_empty() => queued.trim_start().to_owned(),
        None => return q.result.as_ref().map(|(_, activity)| (activity.clone(), None)),
    };
    let activity = Activity {
        text,
        failed: false,
        running: true,
        command: Some("dir.ops_log"),
    };
    Some((activity, compact))
}

fn indicate(ed: &mut Editor) {
    match ed.ext.get::<Queue>().and_then(indicator) {
        Some((activity, Some(compact))) => activity.set_with_compact(ed, ACTIVITY, compact),
        Some((activity, None)) => set_activity(ed, ACTIVITY, Some(activity)),
        None => set_activity(ed, ACTIVITY, None),
    }
}

pub fn busy(ed: &Editor) -> bool {
    ed.ext
        .get::<Queue>()
        .is_some_and(|q| q.running.is_some() || !q.waiting.is_empty())
}

/// Operation ID, completed count and total.
pub fn running(ed: &Editor) -> Option<(u64, usize, usize)> {
    ed.ext
        .get::<Queue>()?
        .running
        .as_ref()
        .map(|r| (r.id, r.done, r.total))
}

pub fn cancel_all(cx: &mut Cx<'_>) -> usize {
    let ed = cx.editor();
    let Some(q) = ed.ext.get_mut::<Queue>() else {
        return 0;
    };
    let mut n = 0;
    if let Some(running) = &mut q.running {
        running.cancel.cancel();
        running.cancel_timers(&mut ed.timers);
        if let Some(line) = q.log.iter_mut().find(|l| l.id == running.id) {
            line.state = "stopping".to_owned();
        }
        n += 1;
    }
    for queued in std::mem::take(&mut q.waiting) {
        if !q.checking.is_empty() {
            keep_sources(
                q,
                &queued.op,
                &Outcome::default(),
                &ResolvedParents::default(),
                &mut String::new(),
            );
        }
        n += 1;
        if let Some(line) = q.log.iter_mut().find(|l| l.id == queued.id) {
            line.state = "cancelled".to_owned();
        }
    }
    q.trim_log(false);
    indicate(cx.editor());
    show_log(cx);
    n
}

async fn runner(core: AsyncCx) {
    while let Ok(Some(mut next)) = core.update(start_next) {
        let mut visits = if next.op.kind == Kind::Move {
            let sources = next.op.items.iter().map(|item| item.from.as_path());
            cancellable(&next.cancel, MoveVisits::new(&core, sources))
                .await
                .unwrap_or_default()
        } else {
            MoveVisits::default()
        };
        let outcome = run(&core, &mut next.op, &next.cancel, &mut visits).await;
        let Ok(painted) = core.update(|cx| refresh_after(cx, &mut next, &outcome, &visits)) else {
            return;
        };
        drop(next.writing);
        let clock = core.services().clock.clone();
        let paint = select(futures_util::future::join_all(painted), clock.sleep(PAINT_WAIT));
        let _ = cancellable(&next.cancel, paint).await;
        let aliases = deletion_parents(&core, &next.op, &outcome).await;
        if core
            .update(|cx| finished(cx, next.id, &next.op, &outcome, &aliases))
            .is_err()
        {
            return;
        }
    }
}

fn start_next(cx: &mut Cx<'_>) -> Option<Queued> {
    let ed = cx.editor();
    let ending = ed.ending();
    let q = ed.ext.get_or_default::<Queue>();
    // Recovery writes can yield between the exit decision and feature shutdown.
    if ending {
        q.waiting.clear();
    }
    let Some(next) = q.waiting.pop_front() else {
        q.runner = false;
        q.running = None;
        indicate(ed);
        return None;
    };
    q.result = None;
    q.running = Some(Running {
        id: next.id,
        kind: next.op.kind,
        current: None,
        reveal: None,
        next_update: None,
        trailing: None,
        cancel: next.cancel.clone(),
        done: 0,
        total: next.op.items.len(),
    });
    WorkerActivity::announce(ed, &next.op.label, Some("dir.ops_cancel"));
    progress(cx);
    Some(next)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Yes,
    Last,
    No,
    All,
    /// No to this question and every later one (`question.stop`).
    NoneMore,
    /// The prompt was aborted or unavailable, or the operation was cancelled.
    Stop,
}

/// Overwriting the source would remove it before use.
pub(crate) fn same_file(kind: Kind, from: &Path) -> String {
    let verb = kind.verb().to_lowercase();
    format!("Cannot {verb} to same file: {}", display_path(from))
}

fn refused(kind: Kind, item: &Item) -> Option<String> {
    let to = item.to.as_deref()?;
    (kind.makes_target() && to == item.from).then(|| same_file(kind, &item.from))
}

/// Only external programs can batch files. Native operations need one step per file.
fn steps(op: &Op) -> VecDeque<Range<usize>> {
    let mut out: VecDeque<Range<usize>> = VecDeque::new();
    let mut bytes = 0;
    for (i, item) in op.items.iter().enumerate() {
        let bunched = matches!(op.kind, Kind::Chgrp | Kind::Chown)
            || (op.kind == Kind::Touch && (HAS_TOUCH || ned_platform::fs::ssh::is_remote(&item.from)));
        let len = item.from.as_os_str().len() + 1;
        match out.back_mut() {
            Some(last)
                if bunched
                    && bytes + len <= attrs::BUNCH_BYTES
                    && crate::jobs::same_host(&op.items[last.start].from, &item.from) =>
            {
                last.end = i + 1;
                bytes += len;
            }
            _ => {
                out.push_back(i..i + 1);
                bytes = len;
            }
        }
    }
    out
}

/// `index` includes skipped files and all files in earlier batches.
fn start_step(cx: &mut Cx<'_>, index: usize, item: &Item, count: usize) {
    let due = cx.services().clock.now() + SHOW_NAME_AFTER;
    let ed = cx.editor();
    let Some(r) = ed.ext.get_mut::<Queue>().and_then(|q| q.running.as_mut()) else {
        return;
    };
    let was_named = r.reveal.is_none() && r.current.is_some();
    if let Some(timer) = r.reveal.take() {
        ed.timers.cancel(timer);
    }
    let path = match r.kind {
        Kind::Archive => item.to.as_ref().unwrap_or(&item.from),
        _ => &item.from,
    };
    r.current = Some((path.clone(), count));
    r.reveal = Some(ed.timers.add(due, None, Callback::Rust(Rc::new(reveal_name))));
    // Clear the old name immediately, even when retrying the first file at the same index.
    if was_named {
        r.next_update = None;
    }
    if r.done != index || was_named {
        r.done = index;
        progress(cx);
    }
}

fn reveal_name(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(r) = ed.ext.get_mut::<Queue>().and_then(|q| q.running.as_mut()) {
        r.reveal = None;
        indicate(ed);
    }
    Ok(Value::Nil)
}

/// Only names occupied at the first lookup are covered by "overwrite all".
/// Later arrivals have no approved revision.
type Taken = FxHashMap<PathBuf, Option<TargetRevision>>;

struct Clashes<'a> {
    visits: &'a mut MoveVisits,
    input: Option<Rc<PendingMenuInput>>,
    /// The initial lookup can go stale. Recheck each conflict before asking.
    taken: Taken,
    linked: LinkedTargets,
    overwrite_all: bool,
    decline_all: bool,
    /// A question can be stopped even while a swap must finish its moves.
    cancel: CancelToken,
}

async fn run(core: &AsyncCx, op: &mut Op, cancel: &CancelToken, visits: &mut MoveVisits) -> Outcome {
    // A single destination lookup belongs to its item. A shared lookup belongs to the whole queue entry.
    if let [item] = op.items.as_slice() {
        let _ = core.update(|cx| start_step(cx, 0, item, 1));
    }
    let duplicate_job = op.duplicates.then(|| Rc::new(cancel.clone()));
    if let Some(job) = &duplicate_job {
        if let Some(buf) = op.origin {
            let _ = core.update(|cx| crate::jobs::stop_on_quit(cx.editor(), buf, job));
        }
        match cancellable(cancel, duplicate_items(core, &op.items, cancel)).await {
            Ok(Ok(items)) if !cancel.is_cancelled() => op.items = items,
            Ok(Err(err)) if !cancel.is_cancelled() => {
                return Outcome {
                    failed: op
                        .items
                        .iter()
                        .map(|item| (item.from.clone(), err.to_string()))
                        .collect(),
                    ..Outcome::default()
                };
            }
            _ => {
                return Outcome {
                    stopped: true,
                    ..Outcome::default()
                };
            }
        }
    }
    let vfs = core.services().vfs.clone();
    let Ok(taken) = cancellable(cancel, in_the_way(&*vfs, op)).await else {
        return Outcome {
            stopped: true,
            ..Outcome::default()
        };
    };
    let mut clashes = Clashes {
        visits,
        input: None,
        linked: LinkedTargets::new(op, &taken),
        taken,
        overwrite_all: op.overwrite,
        decline_all: false,
        cancel: cancel.clone(),
    };
    if op.renames.is_empty() {
        run_items(core, op, cancel, &mut clashes).await
    } else {
        run_together(core, op, cancel, &mut clashes).await
    }
}

/// Stop between cycles so cancellation cannot strand a file under a temporary name.
async fn run_together(
    core: &AsyncCx,
    op: &mut Op,
    cancel: &CancelToken,
    clashes: &mut Clashes<'_>,
) -> Outcome {
    let vfs = core.services().vfs.clone();
    let mut outcome = Outcome::default();
    let renames = op
        .items
        .iter()
        .zip(&op.renames)
        .enumerate()
        .filter_map(|(i, (item, entry))| Some(Rename::new(i, Arc::clone(entry), item.to.clone()?)))
        .collect();
    let Ok(mut batch) = cancellable(cancel, Batch::new(&*vfs, renames)).await else {
        outcome.stopped = true;
        return outcome;
    };
    while !outcome.stopped {
        let Some(rename) = batch.next(cancel).await else {
            outcome.stopped = cancel.is_cancelled();
            break;
        };
        let item = &op.items[rename.field];
        let index = outcome.done.len() + outcome.skipped + outcome.failed.len();
        let _ = core.update(|cx| start_step(cx, index, item, 1));
        let step = Item {
            from: rename.from,
            to: Some(rename.to),
        };
        let mut step = Op::new(Kind::Move, vec![step], None, String::new());
        step.sources.push(rename.entry);
        let ended = if batch.in_cycle() {
            run_items(core, &mut step, &CancelToken::never(), clashes).await
        } else {
            run_items(core, &mut step, cancel, clashes).await
        };
        let left = batch.ended(!ended.done.is_empty()).await;
        let why = ended.failed.into_iter().next().map(|(_, why)| why);
        outcome.notes.extend(ended.notes);
        outcome.stopped |= ended.stopped;
        outcome.incomplete = ended.incomplete;
        match (why, left) {
            // Only the first failure is shown.
            (why, Some(left)) => {
                let why = why.map_or_else(|| left.clone(), |why| format!("{why}; {left}"));
                outcome.failed.insert(0, (item.from.clone(), why));
            }
            (Some(why), None) => outcome.failed.push((item.from.clone(), why)),
            (None, None) if ended.done.is_empty() => outcome.skipped += ended.skipped,
            (None, None) => outcome.done.push(rename.field),
        }
    }
    if outcome.stopped
        && let Some((index, why)) = batch.restore().await
    {
        outcome.failed.insert(0, (op.items[index].from.clone(), why));
    }
    for (index, result) in batch.settled {
        match result {
            Ok(()) => outcome.done.push(index),
            Err(why) => outcome.failed.push((op.items[index].from.clone(), why)),
        }
    }
    outcome.moves = batch.moves;
    outcome
}

/// Only look up completed writes when another destination is occupied. A batch can
/// include equal names from several directories, even on a case-insensitive volume.
#[derive(Default)]
struct BatchTargets {
    names: FxHashSet<PathBuf>,
    indexed: usize,
    by_id: FxHashMap<FileId, SmallVec<[usize; 1]>>,
    without_id: FxHashMap<FileKind, Vec<usize>>,
}

impl BatchTargets {
    async fn contains(
        &mut self,
        vfs: &dyn Vfs,
        items: &[Item],
        done: &[usize],
        to: &Path,
    ) -> io::Result<bool> {
        if self.names.contains(to) {
            return Ok(true);
        }
        let target_path = |i: usize| items[done[i]].to.as_ref().ok_or(io::ErrorKind::InvalidInput);
        let new = &done[self.indexed..];
        let mut paths: Vec<_> = new.iter().filter_map(|&i| items[i].to.clone()).collect();
        paths.push(to.to_owned());
        let mut found = vfs.lstat_many_checked(paths).await?;
        let target = found.pop().ok_or(io::ErrorKind::UnexpectedEof)??;
        if found.len() != new.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        // Some volumes return a zero file index when the identity is unavailable.
        let known = |id: &FileId| id.ino != 0;
        for entry in found {
            let entry = entry?;
            match entry.id.filter(known) {
                Some(id) => self.by_id.entry(id).or_default().push(self.indexed),
                None => self.without_id.entry(entry.kind).or_default().push(self.indexed),
            }
            self.indexed += 1;
        }

        // A file system can equate names even when lowercasing would leave them different.
        let mut candidates = SmallVec::<[usize; 1]>::new();
        if let Some(id) = target.id.filter(known) {
            if let Some(indices) = self.by_id.get(&id) {
                if target.nlink == 1 || target.kind == FileKind::Dir {
                    return Ok(true);
                }
                candidates.extend_from_slice(indices);
            }
            if let Some(indices) = self.without_id.get(&target.kind) {
                candidates.extend_from_slice(indices);
            }
        } else {
            candidates.extend(0..done.len());
        }
        if candidates.is_empty() {
            return Ok(false);
        }

        // Distinct hard links share an id. Where ids are shared or missing, require two
        // distinct names in the directory before allowing a replacement.
        let parent = to.parent().unwrap_or(Path::new("."));
        let names: FxHashSet<_> = vfs.list_dir(parent).await?.into_iter().map(|e| e.name).collect();
        let Some(name) = stored_name(vfs, to, &names).await? else {
            return Ok(true);
        };
        for i in candidates {
            let previous = target_path(i)?;
            if previous.parent() != to.parent() {
                let other = previous.parent().unwrap_or(Path::new("."));
                if vfs.canonicalize(other).await? != vfs.canonicalize(parent).await? {
                    continue;
                }
            }
            if stored_name(vfs, previous, &names)
                .await?
                .is_none_or(|other| other == name)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// A requested spelling need not be the one on disk. Never resolve the last component
/// of a link, since the directory entry being replaced is the link itself.
async fn stored_name<'a>(
    vfs: &dyn Vfs,
    path: &Path,
    names: &'a FxHashSet<OsString>,
) -> io::Result<Option<&'a OsString>> {
    let listed = |path: &Path| path.file_name().and_then(|name| names.get(name));
    if let Some(name) = listed(path) {
        return Ok(Some(name));
    }
    if vfs.lstat(path).await?.is_link() {
        return Ok(None);
    }
    Ok(listed(&vfs.canonicalize(path).await?))
}

/// A directory merge can replace a selected file deep under the destination.
/// Index the source parents only for batches that actually merge directories.
async fn check_merge(
    vfs: &dyn Vfs,
    items: &[Item],
    to: &Path,
    ancestors: &mut Option<FxHashSet<PathBuf>>,
) -> io::Result<()> {
    if items.len() < 2 {
        return Ok(());
    }
    if ancestors.is_none() {
        let parents: FxHashSet<_> = items.iter().filter_map(|item| item.from.parent()).collect();
        let mut dirs = FxHashSet::default();
        for parent in parents {
            dirs.extend(vfs.canonicalize(parent).await?.ancestors().map(Path::to_owned));
        }
        *ancestors = Some(dirs);
    }
    let dest = vfs.canonicalize(to).await?;
    if ancestors.as_ref().is_some_and(|dirs| dirs.contains(&dest)) {
        return Err(io::Error::other("destination contains a selected source"));
    }
    Ok(())
}

/// Editing a file in place need not change its parent's timestamp. Visit only
/// directories present on both sides, treating links as entries, never as trees.
async fn visit_merge_targets(
    vfs: &dyn Vfs,
    from: &Path,
    to: &Path,
    mut visit: impl FnMut(PathBuf, TargetRevision) -> io::Result<()>,
) -> io::Result<()> {
    for root in [from, to] {
        let stat = vfs.lstat(root).await?;
        if stat.kind != FileKind::Dir || stat.is_link() {
            return Err(io::Error::other(REPLACED));
        }
    }
    let mut pending = vec![(from.to_owned(), to.to_owned())];
    while let Some((src, dst)) = pending.pop() {
        let entries = ned_base::Deferred::new(vfs.list_for_completion(&src).await?);
        for batch in entries.chunks(256) {
            let names = batch.iter().map(|entry| dst.join(&entry.name)).collect();
            let found = vfs.lstat_many_checked(names).await?;
            if found.len() != batch.len() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            for (entry, result) in batch.iter().zip(found) {
                let Some(stat) = ned_platform::fs::if_present(result)? else {
                    continue;
                };
                let path = dst.join(&entry.name);
                if entry.stat.kind == FileKind::Dir && stat.kind == FileKind::Dir {
                    if entry.stat.is_link() || stat.is_link() {
                        return Err(io::Error::other(REPLACED));
                    }
                    pending.push((src.join(&entry.name), path.clone()));
                }
                visit(path, TargetRevision::from(&stat))?;
            }
        }
    }
    Ok(())
}

/// Resolve parent aliases only for selected names that could match a destination.
pub(crate) fn selected_names<'a>(
    paths: impl ExactSizeIterator<Item = &'a Path>,
) -> FxHashMap<String, SmallVec<[usize; 1]>> {
    let mut sources = FxHashMap::<String, SmallVec<[usize; 1]>>::default();
    if paths.len() > 1 {
        for (i, path) in paths.enumerate() {
            if let Some(name) = path.file_name() {
                sources
                    .entry(name.to_string_lossy().to_lowercase())
                    .or_default()
                    .push(i);
            }
        }
    }
    sources
}

async fn run_items(core: &AsyncCx, op: &mut Op, cancel: &CancelToken, clashes: &mut Clashes<'_>) -> Outcome {
    let tools = Tools::of(core, cancel);
    let vfs = Arc::clone(&tools.vfs);
    let mut outcome = Outcome::default();
    let mut modes = Vec::new();
    let mut keep: FxHashSet<PathBuf> = FxHashSet::default();
    let mut deletions = Deletions::new(op);
    let mut written = BatchTargets::default();
    let mut source_dirs = None;
    let sources = if op.kind.makes_target() {
        selected_names(op.items.iter().map(|item| item.from.as_path()))
    } else {
        FxHashMap::default()
    };
    let Clashes {
        visits,
        input,
        taken,
        linked,
        overwrite_all,
        decline_all,
        cancel: stop_question,
    } = clashes;
    let mut pending = steps(op);
    'steps: while let Some(step) = pending.pop_front() {
        if cancel.is_cancelled() {
            outcome.stopped = true;
            break;
        }
        let i = step.start;
        let item = &op.items[i];
        if op.items.len() > 1 {
            let _ = core.update(|cx| start_step(cx, i, item, step.len()));
        }
        if keep.contains(&item.from) {
            outcome.skipped += 1;
            continue;
        }
        if step.len() > 1 {
            let items = &op.items[step.clone()];
            let arg = op.arg.as_deref().unwrap_or_default();
            if (op.sources.is_empty() || Entry::check_all(&*vfs, &op.sources[step.clone()]).await.is_ok())
                && attrs::apply_bunch(&tools, op.kind, arg, items).await.is_ok()
            {
                outcome.done.extend(step);
            } else {
                for index in step.rev() {
                    pending.push_front(index..index + 1);
                }
            }
            continue;
        }
        if let Some(note) = refused(op.kind, item) {
            outcome.skipped += 1;
            outcome.notes.push(note);
            continue;
        }
        // Ask about a newly occupied destination on move, but choose a fresh name for a duplicate.
        let mut occupied = false;
        loop {
            if op.duplicates {
                let renamed = next_free_name(&*vfs, &mut op.items[i], taken);
                if cancellable(cancel, renamed).await.is_err() {
                    outcome.stopped = true;
                    break 'steps;
                }
            }
            let item = &op.items[i];
            let mut overwrite = false;
            let mut approved = None;
            let mut replacing = None;
            let mut merge = None;
            let mut overlaps = None;
            if let Some(to) = item.to.as_deref().filter(|_| op.kind.makes_target())
                && let Some(initial) = taken.get(to).copied()
            {
                let Ok(clash) = cancellable(cancel, conflict(&*vfs, &item.from, to)).await else {
                    outcome.stopped = true;
                    break 'steps;
                };
                if clash.is_none() && !occupied {
                    // A move may have freed the name. An exclusive move finding it taken
                    // outweighs a failed lookup on the next pass.
                    taken.remove(to);
                    continue;
                }
                if !outcome.done.is_empty() {
                    let check = written.contains(&*vfs, &op.items, &outcome.done, to);
                    match cancellable(cancel, check).await {
                        Ok(Ok(false)) => {}
                        Ok(Ok(true)) => {
                            let reason = if op.kind == Kind::Move {
                                "another moved file has this name"
                            } else {
                                "another file in this operation has this name"
                            };
                            outcome.failed.push((item.from.clone(), reason.to_owned()));
                            continue 'steps;
                        }
                        Ok(Err(err)) => {
                            outcome
                                .failed
                                .push((item.from.clone(), failure_reason(op.kind, item, &err)));
                            continue 'steps;
                        }
                        Err(_) => {
                            outcome.stopped = true;
                            break 'steps;
                        }
                    }
                }
                if !sources.is_empty()
                    && let Some(name) = to.file_name()
                    && let Some(indices) = sources.get(&name.to_string_lossy().to_lowercase())
                {
                    for &other in indices.iter().filter(|&&other| other != i) {
                        let check = same_entry(&*vfs, &op.items[other].from, to);
                        let Ok(selected) = cancellable(cancel, check).await else {
                            outcome.stopped = true;
                            break 'steps;
                        };
                        if selected {
                            outcome.failed.push((
                                item.from.clone(),
                                "destination is another selected source".to_owned(),
                            ));
                            continue 'steps;
                        }
                    }
                }
                if op.kind == Kind::Move && !matches!(clash, Some(Conflict::CaseChange | Conflict::SameFile))
                {
                    replacing = Some(to);
                    if !*decline_all
                        && !*overwrite_all
                        && let Err(err) = visits.check(core, &item.from, to, stop_question).await
                    {
                        if stop_question.is_cancelled() {
                            outcome.stopped = true;
                            break 'steps;
                        }
                        outcome.failed.push((item.from.clone(), err.to_string()));
                        continue 'steps;
                    }
                }
                if op.kind == Kind::Copy && clash == Some(Conflict::Directories) && !*decline_all {
                    let check = async {
                        check_merge(&*vfs, &op.items, to, &mut source_dirs).await?;
                        if !op.overwrite {
                            let mut targets = ned_base::Deferred::new(FxHashMap::default());
                            visit_merge_targets(&*vfs, &item.from, to, |path, revision| {
                                targets.insert(path, revision);
                                Ok(())
                            })
                            .await?;
                            overlaps = Some(targets);
                        }
                        Ok::<_, io::Error>(())
                    };
                    match cancellable(cancel, check).await {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            outcome.failed.push((item.from.clone(), err.to_string()));
                            continue 'steps;
                        }
                        Err(_) => {
                            outcome.stopped = true;
                            break 'steps;
                        }
                    }
                    merge = Some(to);
                }
                if let Some(compress::Plan::Archive { approved, .. }) = &mut op.compression {
                    // Packing may run long after this question. Bind the final publication too.
                    let inspect = ned_platform::fs::transfer::Destination::inspect(&*vfs, to.to_owned());
                    match cancellable(stop_question, inspect).await {
                        Ok(Ok(dest)) => *approved = Some(Arc::new(dest)),
                        Ok(Err(err)) => {
                            outcome
                                .failed
                                .push((item.from.clone(), failure_reason(op.kind, item, &err)));
                            continue 'steps;
                        }
                        Err(_) => {
                            outcome.stopped = true;
                            break 'steps;
                        }
                    }
                }
                let answer = match clash {
                    Some(Conflict::CaseChange) if op.kind == Kind::Move => Answer::Yes,
                    Some(Conflict::CaseChange | Conflict::SameFile) => {
                        outcome.skipped += 1;
                        outcome.notes.push(same_file(op.kind, &item.from));
                        continue 'steps;
                    }
                    _ if *decline_all => Answer::No,
                    // The batch lookup covered individual entries, not their children.
                    _ if *overwrite_all && initial.is_some() && overlaps.is_none() => {
                        approved = initial.map(|before| {
                            Ok(Approval {
                                id: None,
                                target: linked.current(before),
                            })
                        });
                        Answer::Yes
                    }
                    _ => {
                        let more = pending.iter().any(|step| {
                            op.items[step.start]
                                .to
                                .as_ref()
                                .is_some_and(|p| taken.contains_key(p))
                        });
                        match cancellable(stop_question, approval(&*vfs, to)).await {
                            Ok(before) => {
                                // A failed lookup still allows declining or stopping the
                                // whole batch. It must never authorize a replacement.
                                approved = Some(before);
                                ask_clash(core, to, stop_question, input, more).await
                            }
                            Err(_) => Answer::Stop,
                        }
                    }
                };
                match answer {
                    Answer::Yes => overwrite = true,
                    Answer::Last => {
                        overwrite = true;
                        *decline_all = true;
                    }
                    Answer::All => {
                        overwrite = true;
                        *overwrite_all = true;
                    }
                    Answer::No => {
                        outcome.skipped += 1;
                        continue 'steps;
                    }
                    Answer::NoneMore => {
                        *decline_all = true;
                        outcome.skipped += 1;
                        continue 'steps;
                    }
                    Answer::Stop => {
                        outcome.stopped = true;
                        break 'steps;
                    }
                }
            }
            if cancel.is_cancelled() {
                outcome.stopped = true;
                break 'steps;
            }
            if let (Some(to), Some(mut before)) = (merge, overlaps) {
                // Recheck before starting the merge, so a refusal leaves every
                // destination and its marks untouched, even for a late conflict.
                let inspect = visit_merge_targets(&*vfs, &item.from, to, |path, revision| {
                    if before.remove(&path) != Some(revision) {
                        return Err(io::Error::other(REPLACED));
                    }
                    Ok(())
                });
                let result = cancellable(cancel, inspect).await;
                match result {
                    Ok(Ok(())) if before.is_empty() => {}
                    Ok(result) => {
                        let err = result.err().unwrap_or_else(|| io::Error::other(REPLACED));
                        outcome
                            .failed
                            .push((item.from.clone(), failure_reason(op.kind, item, &err)));
                        continue 'steps;
                    }
                    Err(_) => {
                        outcome.stopped = true;
                        break 'steps;
                    }
                }
            }
            let checked = match (replacing, item.to.as_deref()) {
                (Some(to), _) => visits.check(core, &item.from, to, cancel).await,
                (None, Some(to)) if op.kind == Kind::Move && !overwrite => {
                    visits.check_free(core, &item.from, to, cancel).await
                }
                _ => Ok(()),
            };
            if let Err(err) = checked {
                if cancel.is_cancelled() {
                    outcome.stopped = true;
                    break 'steps;
                }
                outcome.failed.push((item.from.clone(), err.to_string()));
                continue 'steps;
            }
            let moving = linked
                .before_move(&*vfs, &item.from, op.sources.get(i).and_then(|e| e.id))
                .await;
            let result = apply(core, &tools, op, i, overwrite, approved, &mut deletions).await;
            if result.is_err()
                && let Some(dir) = merge
            {
                outcome.partial_merges.push(dir.to_owned());
            }
            match result {
                Ok(ItemResult::Stopped) => {
                    outcome.stopped = true;
                    break 'steps;
                }
                Ok(ItemResult::Skipped) => outcome.skipped += 1,
                Ok(result) => {
                    if let ItemResult::Mode(mode) = result {
                        modes.push(mode);
                    }
                    if let ItemResult::Unpacked { kept } = result {
                        outcome.kept_members += kept;
                        if kept > 0 {
                            outcome.partial_unpacks.push(i);
                        }
                    }
                    if result == ItemResult::CopiedPrefix {
                        outcome.grew.push(i);
                    }
                    outcome.junctions += usize::from(result == ItemResult::Junction);
                    outcome.done.push(i);
                    if let Some(to) = &item.to {
                        taken.insert(to.clone(), None);
                        if op.items.len() > 1 && op.kind.makes_target() {
                            written.names.insert(to.clone());
                        }
                        if op.kind == Kind::Move {
                            outcome.moves.push((item.from.clone(), to.clone()));
                            if let Some(link) = moving {
                                link.after_move(&*vfs, to).await;
                            }
                        }
                    }
                }
                Err(err) if cancel.is_cancelled() && err.kind() == io::ErrorKind::Interrupted => {
                    if matches!(op.kind, Kind::Copy | Kind::Move)
                        && let Some(to) = &item.to
                        && (merge.is_some()
                            || (!overwrite
                                && vfs.lstat_many(vec![to.clone()]).await.iter().any(Option::is_some)))
                    {
                        outcome.incomplete = Some(to.clone());
                    }
                    outcome.stopped = true;
                    break 'steps;
                }
                Err(err)
                    if !overwrite
                        && err.kind() == io::ErrorKind::AlreadyExists
                        && (op.kind == Kind::Move
                            || op.duplicates && !is_directory(&*vfs, &item.from).await) =>
                {
                    if let Some(to) = &item.to {
                        occupied = true;
                        taken.insert(to.clone(), None);
                    }
                    continue;
                }
                Err(err) => {
                    if op.kind.deletes() {
                        // A recursive removal must not bypass a child's failed identity check.
                        keep.extend(item.from.ancestors().skip(1).map(Path::to_path_buf));
                    }
                    if let Some(code) = err.raw_os_error() {
                        outcome
                            .notes
                            .push(format!("{}: OS error {code}", display_path(&item.from)));
                    }
                    outcome
                        .failed
                        .push((item.from.clone(), failure_reason(op.kind, item, &err)));
                }
            }
            break;
        }
    }
    if op.kind == Kind::Chmod && modes.len() == op.items.len() {
        op.message = attrs::mode_message(&*vfs, op, &modes);
    }
    outcome
}

async fn in_the_way(vfs: &dyn Vfs, op: &Op) -> Taken {
    if !op.kind.makes_target() {
        return Taken::default();
    }
    let targets: Vec<PathBuf> = op.items.iter().filter_map(|i| i.to.clone()).collect();
    // Match the final lstat. Directory listings can return birth time instead
    // of Unix ctime, which is needed to detect a rewrite with restored mtime.
    let found = vfs.lstat_many_checked(targets.clone()).await.unwrap_or_default();
    targets
        .into_iter()
        .zip(found)
        .filter_map(|(path, entry)| {
            let stat = entry.ok()?;
            Some((path, Some(TargetRevision::from(&stat))))
        })
        .collect()
}

async fn is_directory(vfs: &dyn Vfs, path: &Path) -> bool {
    let found = vfs.lstat_many(vec![path.to_owned()]).await;
    matches!(found.as_slice(), [Some(entry)] if entry.stat.kind == FileKind::Dir)
}

/// The chosen name may conflict by case or have been taken since the listing.
async fn next_free_name(vfs: &dyn Vfs, item: &mut Item, taken: &Taken) {
    const AT_ONCE: usize = 16;
    if !item.to.as_ref().is_some_and(|to| taken.contains_key(to)) {
        return;
    }
    let name = item.from.file_name().unwrap_or_default();
    for first in (1..).step_by(AT_ONCE) {
        let names: Vec<PathBuf> = (first..first + AT_ONCE)
            .filter_map(|n| duplicate_component(name, n))
            .map(|name| item.from.with_file_name(name))
            .collect();
        let found = vfs.lstat_many(names.clone()).await;
        let free = names
            .into_iter()
            .zip(found)
            .find(|(name, found)| found.is_none() && !taken.contains_key(name));
        if let Some((name, _)) = free {
            item.to = Some(name);
            return;
        }
    }
}

/// An entry can keep its id through an in-place save. Bind an overwrite
/// answer to the contents visible at the question as well as to the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TargetRevision {
    kind: FileKind,
    revision: Revision,
    changed: Option<std::time::SystemTime>,
}

/// Renaming one hard link changes the status time at its other names. Only
/// follow that change if the source still matched the approval before the move.
#[derive(Default)]
struct LinkedTargets(FxHashMap<FileId, LinkedTarget>);

struct LinkedTarget {
    initial: TargetRevision,
    current: TargetRevision,
}

impl LinkedTargets {
    fn new(op: &Op, taken: &Taken) -> Self {
        let mut linked = Self::default();
        if op.kind == Kind::Move && op.items.len() > 1 {
            for &initial in taken.values().flatten() {
                if initial.kind == FileKind::File
                    && initial.revision.links > 1
                    && initial.changed.is_some()
                    && let Some(id) = initial.revision.id.filter(|id| id.ino != 0)
                {
                    linked.0.insert(
                        id,
                        LinkedTarget {
                            initial,
                            current: initial,
                        },
                    );
                }
            }
        }
        linked
    }

    fn current(&self, before: TargetRevision) -> TargetRevision {
        before
            .revision
            .id
            .and_then(|id| self.0.get(&id))
            .filter(|target| target.initial == before)
            .map_or(before, |target| target.current)
    }

    async fn before_move(
        &mut self,
        vfs: &dyn Vfs,
        from: &Path,
        id: Option<FileId>,
    ) -> Option<&mut LinkedTarget> {
        if self.0.is_empty() || id.is_some_and(|id| !self.0.contains_key(&id)) {
            return None;
        }
        let stat = vfs.lstat(from).await.ok()?;
        self.0
            .get_mut(&stat.id?)
            .filter(|target| target.current == TargetRevision::from(&stat))
    }
}

impl LinkedTarget {
    async fn after_move(&mut self, vfs: &dyn Vfs, to: &Path) {
        if let Ok(after) = vfs.lstat(to).await
            && after.kind == self.current.kind
            && Revision::from(&after) == self.current.revision
        {
            self.current.changed = after.entry_time;
        }
    }
}

impl From<&Stat> for TargetRevision {
    fn from(stat: &Stat) -> Self {
        Self {
            kind: stat.kind,
            revision: Revision::from(stat),
            changed: stat.entry_time,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Approval {
    /// An individual question checks the entry id as well as the batch revision.
    id: Option<EntryId>,
    target: TargetRevision,
}

impl Approval {
    async fn check(&self, vfs: &dyn Vfs, path: &Path) -> io::Result<()> {
        let unchanged = if self.id.is_some() {
            *self == approval(vfs, path).await?
        } else {
            self.target == TargetRevision::from(&vfs.lstat(path).await?)
        };
        if !unchanged {
            return Err(io::Error::other(REPLACED));
        }
        Ok(())
    }
}

pub(crate) async fn approval(vfs: &dyn Vfs, path: &Path) -> io::Result<Approval> {
    let id = vfs
        .entry_ids(vec![path.to_owned()])
        .await?
        .pop()
        .ok_or_else(|| io::Error::other(REPLACED))??;
    let stat = vfs.lstat(path).await?;
    if id.kind() != stat.kind || id.moved_identity().0.zip(stat.id).is_some_and(|(a, b)| a != b) {
        return Err(io::Error::other(REPLACED));
    }
    Ok(Approval {
        id: Some(id),
        target: TargetRevision::from(&stat),
    })
}

async fn ask_clash(
    core: &AsyncCx,
    to: &Path,
    cancel: &CancelToken,
    input: &mut Option<Rc<PendingMenuInput>>,
    more: bool,
) -> Answer {
    let name = display_name(to);
    let label = format!("Overwrite '{name}'? ");
    // The prompt releases its hold while open. When it closes, collect only
    // the keys already waiting, then let the user work during the transfer.
    let Ok(Some((asker, queued, _guard))) = core.update(|cx| {
        let mut asker = Asker::focused(cx.editor(), cancel.clone())?;
        let id = cx.editor().cmdloop.new_invocation();
        asker.inv = Some(id);
        let now = cx.services().clock.now();
        cx.gate()
            .hold(id, "dir.overwrite".into(), now, Default::default());
        let queued = more.then(|| PendingMenuInput::reserve(cx, id, cancel.clone()));
        Some((asker, queued, EntryGuard::new(cx, move |cx| cx.gate().finish(id))))
    }) else {
        return Answer::Stop;
    };
    if let Some(keys) = input.take() {
        keys.opened();
    }
    loop {
        let Ok(choice) = read_choice(core, asker.clone(), QUESTION_MAP, &label, ANSWERS).await else {
            return Answer::Stop;
        };
        if let Some(answer) = Answer::of(&choice) {
            if matches!(answer, Answer::Yes | Answer::No) {
                *input = queued;
            } else if let Some(keys) = queued {
                keys.opened();
            }
            return answer;
        }
        if let Some(keys) = &queued {
            keys.opened();
        }
    }
}

pub(crate) const ANSWERS: &str = "(\\[question.yes], \\[question.no], \\[question.all], \\[question.stop]) ";

impl Answer {
    pub(crate) fn of(choice: &KeyAnswer) -> Option<Answer> {
        let KeyAnswer::Answer(answer) = choice else {
            return None;
        };
        match &**answer {
            choice::YES => Some(Answer::Yes),
            choice::LAST => Some(Answer::Last),
            choice::NO => Some(Answer::No),
            choice::ALL => Some(Answer::All),
            choice::STOP => Some(Answer::NoneMore),
            _ => None,
        }
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum ItemResult {
    Mode(attrs::ModeChange),
    Unpacked { kept: usize },
    CopiedPrefix,
    Done,
    Junction,
    Skipped,
    Stopped,
}

/// Resolve the link's parent first because `..` climbs from the physical directory.
async fn relative_target(vfs: &dyn Vfs, from: &Path, to: &Path) -> io::Result<PathBuf> {
    let dir = to.parent().unwrap_or(to);
    let real = vfs.canonicalize(dir).await?;
    let target = if real == dir {
        relative_path(dir, from)
    } else {
        let source = match (from.parent(), from.file_name()) {
            (Some(parent), Some(name)) => vfs.canonicalize(parent).await?.join(name),
            _ => from.to_owned(),
        };
        relative_path(&real, &source)
    };
    Ok(if target.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        ned_platform::path::into_shown(target)
    })
}

/// Offer a junction only for the platform's privilege error.
async fn symlink_item(
    core: &AsyncCx,
    tools: &Tools,
    op: &Op,
    index: usize,
    to: &Path,
    approved: Option<&Approval>,
) -> io::Result<ItemResult> {
    let from = &op.items[index].from;
    if !crate::jobs::same_host(from, to) {
        return Err(ned_platform::fs::ssh::across_hosts());
    }
    let target = if op.kind == Kind::RelativeSymlink {
        relative_target(&*tools.vfs, from, to).await?
    } else {
        from.to_owned()
    };
    if let Some(before) = approved {
        before.check(&*tools.vfs, to).await?;
    }
    tools.cancel.check().map_err(|_| io::ErrorKind::Interrupted)?;
    let made = if approved.is_some() {
        tools.vfs.replace_symlink(&target, to).await
    } else {
        tools.vfs.symlink(&target, to).await
    };
    let Err(err) = made else {
        return Ok(ItemResult::Done);
    };
    let Some(refusal) = SymlinkPrivilege::from_error(&err) else {
        return Err(err);
    };
    let message = core
        .read(|r| {
            let mut keys = op.origin.map_or_else(
                || KeyNames::here(r.editor()),
                |buf| KeyNames::new(r.editor(), buf),
            );
            keys.substitute(&refusal.to_string()).into_owned()
        })
        .map_err(io::Error::other)?;
    let Some(question) = refusal.junction_question() else {
        return Err(io::Error::new(err.kind(), message));
    };
    let Some(asker) = core
        .read(|r| Asker::focused(r.editor(), tools.cancel.clone()))
        .map_err(io::Error::other)?
    else {
        return Ok(ItemResult::Stopped);
    };
    let name = display_name(to);
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(format!("{message}  {name}: {question} ")),
    };
    match ask(core, asker, &spec, None).await {
        Ok(ArgValue::Bool(true)) => {
            core.update(|cx| {
                cx.editor()
                    .message(format!("Creating junction {name} (\\[dir.ops_cancel] to stop)"))
            })
            .map_err(io::Error::other)?;
            // The junction question gives both paths time to change.
            if let Some(entry) = op.sources.get(index) {
                entry.check_at(&*tools.vfs, from).await?;
            }
            if let Some(before) = approved {
                before.check(&*tools.vfs, to).await?;
            }
            tools.cancel.check().map_err(|_| io::ErrorKind::Interrupted)?;
            tools
                .vfs
                .junction(from, to, approved.is_some())
                .await
                .map(|()| ItemResult::Junction)
        }
        Ok(ArgValue::Bool(false)) => Ok(ItemResult::Skipped),
        Err(CmdError::Quit | CmdError::Cancelled) => Ok(ItemResult::Stopped),
        Err(err) => Err(io::Error::other(err.to_string())),
        _ => Err(io::Error::other("Expected a yes or no answer")),
    }
}

fn failure_reason(kind: Kind, item: &Item, err: &io::Error) -> String {
    let reason = ned_core::files::io_reason(err);
    match &item.to {
        Some(to) => format!("{} to {}: {reason}", kind.verb(), display_path(to)),
        None => reason,
    }
}

async fn apply(
    core: &AsyncCx,
    tools: &Tools,
    op: &Op,
    index: usize,
    overwrite: bool,
    approved: Option<io::Result<Approval>>,
    deletions: &mut Deletions,
) -> io::Result<ItemResult> {
    let item = &op.items[index];
    let (vfs, kind, arg) = (&*tools.vfs, op.kind, op.arg.as_deref().unwrap_or_default());
    if !kind.deletes()
        && let Some(entry) = op.sources.get(index)
    {
        entry.check_at(vfs, &item.from).await?;
    }
    let to = || {
        item.to
            .as_deref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no target"))
    };
    let approved = approved.transpose()?;
    if !matches!(kind, Kind::Symlink | Kind::RelativeSymlink)
        && let Some(before) = &approved
    {
        before.check(vfs, to()?).await?;
    }
    // Source and overwrite checks can be slow. Some writes have no cancellation token.
    tools.cancel.check().map_err(|_| io::ErrorKind::Interrupted)?;
    match kind {
        Kind::Copy => {
            let opts = CopyOpts {
                overwrite,
                recursive: true,
                preserve: true,
            };
            let copied = vfs
                .copy_cancellable(&item.from, to()?, opts, tools.cancel.clone())
                .await?;
            if copied.source_grew {
                return Ok(ItemResult::CopiedPrefix);
            }
            Ok(())
        }
        Kind::Move => vfs
            .move_cancellable(&item.from, to()?, overwrite, tools.cancel.clone())
            .await
            .map(drop),
        Kind::Delete | Kind::Trash => deletions.apply(core, tools, op, index).await,
        Kind::Mkdir => {
            if vfs
                .lstat_many(vec![item.from.clone()])
                .await
                .into_iter()
                .flatten()
                .next()
                .is_some()
            {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "File exists"));
            }
            tools.cancel.check().map_err(|_| io::ErrorKind::Interrupted)?;
            vfs.create_dir_all(&item.from).await
        }
        Kind::Symlink | Kind::RelativeSymlink => {
            return symlink_item(core, tools, op, index, to()?, approved.as_ref()).await;
        }
        Kind::Hardlink => match &approved {
            Some(before) => replace_link(vfs, &item.from, to()?, Link::Hard(before), &tools.cancel).await,
            None => vfs.hard_link(&item.from, to()?).await,
        },
        Kind::Chmod => {
            return attrs::change_mode(tools, arg, &item.from)
                .await
                .map(ItemResult::Mode);
        }
        Kind::Chgrp | Kind::Chown | Kind::Touch => attrs::apply(tools, kind, arg, item).await,
        Kind::Compress | Kind::Archive => return compress::apply(core, tools, op, index).await,
    }?;
    Ok(ItemResult::Done)
}

/// Track changes that deleting one selected entry makes to other selected entries.
#[derive(Default)]
struct Deletions {
    dirs: FxHashMap<PathBuf, SelectedDir>,
    last: FxHashMap<FileId, usize>,
    links: FxHashMap<FileId, RemovedLink>,
}

struct SelectedDir {
    index: usize,
    remaining: Option<Remaining>,
}

/// Only expand branches that lead to another selected entry. Removing a
/// grandchild changes the unmarked directory above it, but not its parent.
struct Remaining {
    entries: FxHashMap<OsString, Stat>,
    branches: FxHashMap<OsString, Remaining>,
}

impl Remaining {
    async fn read(vfs: &dyn Vfs, path: &Path) -> io::Result<Self> {
        let entries = vfs.list_dir(path).await?;
        Ok(Self {
            entries: entries.into_iter().map(|e| (e.name, e.stat)).collect(),
            branches: FxHashMap::default(),
        })
    }

    async fn check(
        &self,
        tools: &Tools,
        path: &Path,
        links: &FxHashMap<FileId, RemovedLink>,
    ) -> io::Result<()> {
        let vfs = &*tools.vfs;
        let mut pending = vec![(path.to_owned(), self)];
        while let Some((dir, expected)) = pending.pop() {
            let current = vfs.list_dir(&dir).await?;
            if current.len() != expected.entries.len() {
                return Err(io::Error::other(REPLACED));
            }
            for entry in current {
                let old = expected
                    .entries
                    .get(&entry.name)
                    .ok_or_else(|| io::Error::other(REPLACED))?;
                if let Some(branch) = expected.branches.get(&entry.name) {
                    if !entry.stat.moves_as(old) {
                        return Err(io::Error::other(REPLACED));
                    }
                    pending.push((dir.join(entry.name), branch));
                } else if old != &entry.stat || old.entry_time != entry.stat.entry_time {
                    // A sibling may be another name for a file we just unlinked.
                    let link = old
                        .id
                        .and_then(|id| links.get(&id))
                        .ok_or_else(|| io::Error::other(REPLACED))?;
                    if !entry.stat.is_unchanged(old) {
                        return Err(io::Error::other(REPLACED));
                    }
                    let child = dir.join(entry.name);
                    let stat = vfs.lstat(&child).await?;
                    if !stat.is_unchanged(&entry.stat) {
                        return Err(io::Error::other(REPLACED));
                    }
                    link.verify(tools, &child, &stat).await?;
                }
            }
        }
        Ok(())
    }
}

// Unlinking one name changes the status time at all the others. Only
// follow that change if the link count and the bytes still agree.
struct RemovedLink {
    hash: u128,
    remaining: u64,
    trashed: bool,
}

impl RemovedLink {
    async fn verify(&self, tools: &Tools, path: &Path, stat: &Stat) -> io::Result<()> {
        let count = stat.nlink == self.remaining || self.trashed && stat.nlink == self.remaining + 1;
        if !count || linked_hash(tools, path, stat).await? != self.hash {
            return Err(io::Error::other(REPLACED));
        }
        Ok(())
    }
}

async fn linked_hash(tools: &Tools, path: &Path, stat: &Stat) -> io::Result<u128> {
    let reader = io::Read::take(tools.vfs.open_reader(path).await?, stat.len);
    let hash = tools
        .cpu
        .run(Prio::Io, tools.cancel.clone(), move |_| {
            ned_platform::fs::ops::content_hash(reader)
        })
        .await
        .map_err(|_| io::ErrorKind::Interrupted)??;
    let now = tools.vfs.lstat(path).await?;
    if !now.unchanged_in_place(stat) || now.nlink != stat.nlink {
        return Err(io::Error::other(REPLACED));
    }
    Ok(hash)
}

impl Deletions {
    fn new(op: &Op) -> Self {
        let mut checks = Self::default();
        if op.kind.deletes() && op.items.len() > 1 {
            for (index, entry) in op.sources.iter().enumerate() {
                if entry.ls.kind == FileType::Dir {
                    checks.dirs.insert(
                        entry.path.clone(),
                        SelectedDir {
                            index,
                            remaining: None,
                        },
                    );
                } else if let Some(id) = entry.id {
                    checks.last.insert(id, index);
                }
            }
        }
        checks
    }

    async fn apply(&mut self, core: &AsyncCx, tools: &Tools, op: &Op, index: usize) -> io::Result<()> {
        let vfs = &*tools.vfs;
        let path = &op.items[index].from;
        let (id, changed) = seen(op, index)?;
        self.check_parent(vfs, op, path).await?;
        let remaining = self.dirs.remove(path).and_then(|d| d.remaining);
        let file = id.listed_identity().0.filter(|id| id.ino != 0);
        let previous = file.and_then(|key| self.links.get(&key));
        // Windows can release a handle only after a writer has finished.
        // Check the contents on each attempt, after waiting for jobs.
        let attempt = async || {
            let mut removed = None;
            if let Some(remaining) = &remaining {
                remaining.check(tools, path, &self.links).await?;
            } else if let Some(entry) = op.sources.get(index) {
                let time = if previous.is_some() { None } else { *changed };
                let stat = entry.check_contents(vfs, time).await?;
                if let Some(link) = previous {
                    link.verify(tools, path, &stat).await?;
                }
                if stat.kind == FileKind::File
                    && stat.nlink > 1
                    && index + 1 < op.items.len()
                    && let Some(file) = file
                    && stat.id == Some(file)
                    && (self.last.get(&file).is_some_and(|&last| last > index)
                        || path.ancestors().skip(1).any(|p| self.dirs.contains_key(p)))
                    && !ned_platform::fs::ssh::is_remote(path)
                {
                    let hash = match previous {
                        Some(link) => link.hash,
                        None => linked_hash(tools, path, &stat).await?,
                    };
                    removed = Some((
                        file,
                        RemovedLink {
                            hash,
                            remaining: stat.nlink - 1,
                            trashed: op.kind == Kind::Trash,
                        },
                    ));
                }
            }
            tools.cancel.check().map_err(|_| io::ErrorKind::Interrupted)?;
            if op.kind == Kind::Delete {
                vfs.remove_entry(path, id, tools.cancel.clone()).await?;
            } else {
                vfs.trash_entry(path, id).await?;
            }
            Ok(removed)
        };
        let removed = if op.kind == Kind::Delete
            && ned_platform::RUNNING_ON_WINDOWS
            && !ned_platform::fs::ssh::is_remote(path)
        {
            remove_on_windows(core, tools, path, attempt).await?
        } else {
            attempt().await?
        };
        if let Some((file, link)) = removed {
            self.links.insert(file, link);
        }
        Ok(())
    }

    /// Save the listings up to every selected ancestor before the first
    /// removal below it. A failed step keeps all those ancestors in place.
    async fn check_parent(&mut self, vfs: &dyn Vfs, op: &Op, path: &Path) -> io::Result<()> {
        if self.dirs.is_empty() {
            return Ok(());
        }
        let mut child = path;
        for ancestor in path.ancestors().skip(1) {
            let Some(dir) = self.dirs.get_mut(ancestor) else {
                continue;
            };
            let first = dir.remaining.is_none();
            dir.removing(vfs, &op.sources[dir.index], child).await?;
            if !first {
                // The first removal already accounted for this directory above.
                break;
            }
            child = ancestor;
        }
        Ok(())
    }
}

impl SelectedDir {
    async fn removing(&mut self, vfs: &dyn Vfs, parent: &Entry, path: &Path) -> io::Result<()> {
        use std::collections::hash_map::Entry::{Occupied, Vacant};

        let mut remaining = match &mut self.remaining {
            Some(remaining) => remaining,
            None => {
                let remaining = Remaining::read(vfs, &parent.path).await?;
                parent.check_contents(vfs, None).await?;
                self.remaining.insert(remaining)
            }
        };
        let mut at = parent.path.clone();
        for name in path
            .strip_prefix(&parent.path)
            .map_err(|_| io::Error::other(REPLACED))?
        {
            at.push(name);
            if at == path {
                remaining.entries.remove(name);
                break;
            }
            let listed = remaining
                .entries
                .get(name)
                .filter(|s| s.kind == FileKind::Dir && !s.is_link())
                .ok_or_else(|| io::Error::other(REPLACED))?;
            remaining = match remaining.branches.entry(name.to_owned()) {
                Occupied(branch) => branch.into_mut(),
                Vacant(branch) => {
                    // No earlier deletion touched this branch. Check its original
                    // directory entry before accepting the new listing as a baseline.
                    let children = Remaining::read(vfs, &at).await?;
                    let now = vfs.lstat_many(vec![at.clone()]).await.pop().flatten();
                    if !now.is_some_and(|e| e.stat == *listed && e.stat.entry_time == listed.entry_time) {
                        return Err(io::Error::other(REPLACED));
                    }
                    branch.insert(children)
                }
            };
        }
        Ok(())
    }
}

fn seen(op: &Op, index: usize) -> io::Result<&(EntryId, Option<SystemTime>)> {
    match op.seen.get(index) {
        Some(Ok(entry)) => Ok(entry),
        Some(Err(reason)) => Err(io::Error::other(reason.clone())),
        None => Err(io::Error::other("nobody was asked about it")),
    }
}

/// An edited target replaces only the link shown in the listing.
pub(crate) enum Link<'a> {
    Hard(&'a Approval),
    Retarget(&'a Entry),
}

/// Stage the link first so a failed link, even across volumes, leaves the destination intact.
pub(crate) async fn replace_link(
    vfs: &dyn Vfs,
    from: &Path,
    to: &Path,
    link: Link<'_>,
    cancel: &CancelToken,
) -> io::Result<()> {
    for i in 0..TEMPORARY_NAMES {
        cancel.check().map_err(|_| io::ErrorKind::Interrupted)?;
        let tmp = to.with_file_name(format!(".#link-{i}"));
        if tmp == to {
            continue;
        }
        let create = if matches!(link, Link::Hard(_)) {
            vfs.hard_link(from, &tmp)
        } else {
            vfs.symlink(from, &tmp)
        };
        match create.await {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
            Ok(()) => {
                let result = async {
                    cancel.check().map_err(|_| io::ErrorKind::Interrupted)?;
                    match link {
                        Link::Hard(before) => before.check(vfs, to).await?,
                        Link::Retarget(entry) => entry.check_at(vfs, to).await?,
                    }
                    cancel.check().map_err(|_| io::ErrorKind::Interrupted)?;
                    vfs.rename(&tmp, to).await
                }
                .await;
                let Err(err) = result else {
                    return Ok(());
                };
                return Err(match ned_platform::fs::if_present(vfs.remove_file(&tmp).await) {
                    Ok(_) => err,
                    Err(left) => {
                        io::Error::other(format!("{err}. Could not remove {}: {left}", display_path(&tmp)))
                    }
                });
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "No temporary name is free",
    ))
}

/// On Windows a job's working directory can block deletion even after all file reads close.
async fn remove_on_windows<T>(
    core: &AsyncCx,
    tools: &Tools,
    path: &Path,
    attempt: impl AsyncFn() -> io::Result<T>,
) -> io::Result<T> {
    let _watches = core.services().watch.pause_tree(path).await;
    let mut retried = false;
    loop {
        tools
            .jobs
            .stop_in(
                path,
                &[
                    ned_proc::Owner::Feature("git.read"),
                    ned_proc::Owner::Feature("dir.preview"),
                ],
            )
            .await;
        if tools.cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match attempt().await {
            Err(error) if ned_platform::fs::ops::sharing_violation(&error) => {
                if retried {
                    let path = path.to_owned();
                    let message = tools
                        .cpu
                        .run(Prio::Io, tools.cancel.clone(), move |cancel| {
                            ned_platform::fs::ops::in_use_message(&path, cancel)
                        })
                        .await
                        .map_err(|_| io::Error::from(io::ErrorKind::Interrupted))??;
                    return Err(io::Error::new(error.kind(), message));
                }
                retried = true;
                core.services().clock.sleep(IN_USE_PAUSE).await;
            }
            result => return result,
        }
    }
}

/// Publish the latest count once per interval, even if the next item is still running.
fn progress(cx: &mut Cx<'_>) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(q) = ed.ext.get_mut::<Queue>() else {
        return;
    };
    let Some(r) = &mut q.running else {
        return;
    };
    if let Some(due) = r.next_update
        && now < due
    {
        r.trailing.get_or_insert_with(|| {
            let callback = Callback::Rust(Rc::new(|cx, _| {
                progress(cx);
                Ok(Value::Nil)
            }));
            ed.timers.add(due, None, callback)
        });
        return;
    }
    if let Some(timer) = r.trailing.take() {
        ed.timers.cancel(timer);
    }
    r.next_update = Some(now + PROGRESS_EVERY);
    if let Some(line) = q.log.iter_mut().find(|l| l.id == r.id) {
        let label = if r.cancel.is_cancelled() {
            "stopping"
        } else {
            "running"
        };
        line.state = format!("{label} {}/{}", r.done, r.total);
    }
    indicate(ed);
    show_log(cx);
}

/// A queued deletion may rely on this transfer. Keep the whole confirmed batch together.
fn keep_sources(q: &mut Queue, op: &Op, outcome: &Outcome, aliases: &ResolvedParents, message: &mut String) {
    q.checking.retain(|request| request.strong_count() > 0);
    if !q.has_pending_deletions() {
        return;
    }
    let sources: FxHashSet<&Path> = match &op.compression {
        Some(compress::Plan::Archive { paths, .. }) => paths.iter().map(PathBuf::as_path).collect(),
        Some(compress::Plan::Files(_)) => {
            // A declined member can still have its only copy in the original archive.
            let mut done: FxHashSet<_> = outcome.done.iter().copied().collect();
            for i in &outcome.partial_unpacks {
                done.remove(i);
            }
            op.items
                .iter()
                .enumerate()
                .filter(|(i, _)| !done.contains(i))
                .map(|(_, item)| item.from.as_path())
                .collect()
        }
        None if matches!(op.kind, Kind::Copy | Kind::Move) => {
            op.items.iter().map(|item| item.from.as_path()).collect()
        }
        None => return,
    };
    block_deletions(
        q,
        &sources,
        aliases,
        &format!("{} did not finish", op.label),
        message,
    );
}

type ResolvedParents = FxHashMap<PathBuf, PathBuf>;

fn block_deletions(
    q: &mut Queue,
    sources: &FxHashSet<&Path>,
    aliases: &ResolvedParents,
    reason: &str,
    message: &mut String,
) {
    let resolve = |path: &Path| Some(aliases.get(path.parent()?)?.join(path.file_name()?));
    let resolved: Vec<_> = sources.iter().filter_map(|p| resolve(p)).collect();
    let paths: FxHashSet<_> = sources
        .iter()
        .copied()
        .chain(resolved.iter().map(PathBuf::as_path))
        .collect();
    let parents: FxHashSet<_> = paths.iter().flat_map(|p| p.ancestors().skip(1)).collect();
    let affected = |path: &Path| parents.contains(path) || buffer::touched(path, &paths);
    let overlaps = |path: &Path| affected(path) || resolve(path).is_some_and(|real| affected(&real));
    for request in q.checking.iter().filter_map(Weak::upgrade) {
        if request.files.iter().any(|file| overlaps(&file.path)) {
            request.blocked_by.get_or_init(|| reason.to_owned());
        }
    }
    q.waiting.retain(|job| {
        if !job.op.kind.deletes() || !job.op.items.iter().any(|item| overlaps(&item.from)) {
            return true;
        }
        if let Some(line) = q.log.iter_mut().find(|line| line.id == job.id) {
            line.state = format!("not deleted because {reason}");
        }
        message.push_str(&format!(". Cancelled {}", job.op.label));
        false
    });
}

/// A transfer and a queued deletion can use different links to the same directory.
/// Resolve each parent once, never the final link that would itself be deleted.
async fn deletion_parents(core: &AsyncCx, op: &Op, outcome: &Outcome) -> ResolvedParents {
    let mut aliases = ResolvedParents::default();
    let protect_sources = (!outcome.complete() || !outcome.grew.is_empty())
        && (matches!(op.kind, Kind::Copy | Kind::Move) || op.compression.is_some());
    if outcome.moves.is_empty() && !protect_sources {
        return aliases;
    }
    let Ok(mut dirs) = core.read(|r| {
        let mut dirs = FxHashSet::default();
        let mut add = |p: &Path| dirs.extend(p.parent().map(Path::to_owned));
        if let Some(q) = r.editor().ext.get::<Queue>() {
            for request in q.checking.iter().filter_map(Weak::upgrade) {
                for entry in &request.files {
                    add(&entry.path);
                }
            }
            for job in q.waiting.iter().filter(|job| job.op.kind.deletes()) {
                for item in &job.op.items {
                    add(&item.from);
                }
            }
        }
        dirs
    }) else {
        return aliases;
    };
    if dirs.is_empty() {
        return aliases;
    }
    dirs.extend(
        outcome
            .moves
            .iter()
            .filter_map(|(_, to)| to.parent().map(Path::to_owned)),
    );
    if protect_sources {
        dirs.extend(
            op.items
                .iter()
                .filter_map(|item| item.from.parent().map(Path::to_owned)),
        );
        if let Some(compress::Plan::Archive { paths, .. }) = &op.compression {
            dirs.extend(paths.iter().filter_map(|p| p.parent().map(Path::to_owned)));
        }
    }
    for dir in dirs {
        if let Ok(real) = core.services().vfs.canonicalize(&dir).await
            && real != dir
        {
            aliases.insert(dir, real);
        }
    }
    aliases
}

fn finished(cx: &mut Cx<'_>, id: u64, op: &Op, outcome: &Outcome, aliases: &ResolvedParents) {
    let summary = summary(op, outcome);
    let failed = !outcome.failed.is_empty();
    if failed {
        cx.editor().ext.get_or_default::<Queue>().result = Some((
            id,
            Activity {
                text: format!("{} ✗", op.kind.verb()),
                failed: true,
                running: false,
                command: Some("dir.ops_log"),
            },
        ));
    }
    if failed && op.kind.deletes() {
        let due = cx.services().clock.now() + Duration::from_secs(3);
        cx.editor().timers.add(
            due,
            None,
            Callback::Rust(Rc::new(move |cx, _| {
                let ed = cx.editor();
                if let Some(q) = ed.ext.get_mut::<Queue>()
                    && q.result.as_ref().is_some_and(|(last, _)| *last == id)
                {
                    q.result = None;
                    indicate(ed);
                }
                Ok(Value::Nil)
            })),
        );
    }
    let ed = cx.editor();
    if let Some(line) = ed
        .ext
        .get_mut::<Queue>()
        .and_then(|q| q.log.iter_mut().find(|l| l.id == id))
    {
        line.state.clone_from(&summary);
        line.details = outcome
            .failed
            .iter()
            .map(|(path, err)| format!("{}: {err}", display_path(path)))
            .chain(outcome.notes.iter().cloned())
            .collect();
        if !op.unmark.is_empty() {
            // A yank can move files from listings that are no longer visible.
            for (from, _) in &outcome.moves {
                line.details.push(display_path(from));
            }
        }
    }
    let clean = outcome.complete();
    let mut message = match &op.message {
        Some(message) if clean => message.clone(),
        _ => summary,
    };
    let q = ed.ext.get_or_default::<Queue>();
    if !clean {
        keep_sources(q, op, outcome, aliases, &mut message);
    } else if !outcome.grew.is_empty() {
        let sources = outcome.grew.iter().map(|&i| op.items[i].from.as_path()).collect();
        block_deletions(
            q,
            &sources,
            aliases,
            "the source grew during copying",
            &mut message,
        );
    }
    // A directory keeps its identity when a move puts a new file inside it.
    // A deletion confirmed before that move could erase the only copy.
    if !outcome.moves.is_empty() && q.has_pending_deletions() {
        let targets = outcome.moves.iter().map(|(_, to)| to.as_path()).collect();
        block_deletions(
            q,
            &targets,
            aliases,
            "a move changed the destination",
            &mut message,
        );
    }
    q.trim_log(true);
    ed.message_literal(message);
    show_log(cx);
}

fn refresh_after(
    cx: &mut Cx<'_>,
    queued: &mut Queued,
    outcome: &Outcome,
    visits: &MoveVisits,
) -> Vec<tokio::sync::oneshot::Receiver<()>> {
    let op = &mut queued.op;
    // A slow repaint must not reveal the last file after its work has finished.
    let ed = cx.editor();
    if let Some(r) = ed.ext.get_mut::<Queue>().and_then(|q| q.running.as_mut()) {
        r.cancel_timers(&mut ed.timers);
        r.current = None;
        r.done = outcome.done.len() + outcome.skipped + outcome.failed.len();
        r.next_update = None;
        progress(cx);
    }
    let ed = cx.editor();
    let moves = buffer::MoveIndex::new(&outcome.moves);
    if !op.renames.is_empty() {
        // A parent may also have moved in the same batch.
        for &index in &outcome.done {
            let item = &mut op.items[index];
            item.to = buffer::moved(&item.from, &moves).or(item.to.take());
        }
    }
    let mut unmarked = FxHashSet::default();
    for &i in &outcome.done {
        let Some(marks) = op.unmark.get(i) else { continue };
        for (buf, key) in marks {
            if let Some(d) = buffer::state_mut(ed, *buf)
                && d.mark(key) == Some(marks::MARKED)
                && d.tree.get(key).is_some_and(|e| e.path == op.items[i].from)
            {
                d.set_mark(key, None);
                unmarked.insert(*buf);
            }
        }
    }
    let mut dirs: Vec<PathBuf> = op
        .items
        .iter()
        .flat_map(|i| [Some(&i.from), i.to.as_ref()])
        .flatten()
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    // Creating `a/b` also changes the listing containing `a`. Remote listings have no watch.
    dirs.extend(
        op.origin
            .and_then(|origin| buffer::state(ed, origin))
            .map(|d| d.root.clone()),
    );
    let done = outcome.done.iter().filter_map(|&i| op.items.get(i));
    let mut redirected = Vec::new();
    let mut gone: Vec<PathBuf> = if op.kind == Kind::Move {
        redirected = buffer::follow_moves(cx, &moves, visits);
        outcome
            .moves
            .iter()
            .flat_map(|(from, to)| [from.clone(), to.clone()])
            .collect()
    } else if op.kind.removes() {
        let removed: Vec<_> = done.map(|item| item.from.clone()).collect();
        buffer::follow_removals(cx, &removed);
        removed
    } else {
        let made: Vec<_> = done
            .filter_map(|item| item.to.clone())
            .chain(outcome.partial_merges.iter().cloned())
            .collect();
        buffer::follow_replaced(cx, &made);
        made
    };
    let links = buffer::follow_links(cx, redirected, &gone);
    gone.extend(links);
    dirs.extend(gone.iter().filter_map(|path| Some(path.parent()?.to_path_buf())));
    dirs.sort();
    dirs.dedup();
    place_on_results(cx.editor(), op, outcome, queued.point.as_ref());
    let painted = refresh_dirs(cx, &dirs, &gone);
    for buf in unmarked {
        buffer::rerender(cx, buf);
    }
    painted
}

/// Set marks and point before requesting the refresh.
fn place_on_results(ed: &mut Editor, op: &Op, outcome: &Outcome, point: Option<&buffer::OpPoint>) {
    let (Some(view), Some(origin)) = (op.view, op.origin) else {
        return;
    };
    let done = outcome.done.iter().filter_map(|&i| op.items.get(i));
    let results: Vec<&Path> = match op.kind {
        Kind::Copy
        | Kind::Move
        | Kind::Symlink
        | Kind::RelativeSymlink
        | Kind::Hardlink
        | Kind::Compress
        | Kind::Archive => done.filter_map(|item| item.to.as_deref()).collect(),
        Kind::Mkdir => done.map(|item| item.from.as_path()).collect(),
        _ => return,
    };
    let current = buffer::OpPoint::capture(ed, view, origin);
    let Some(d) = buffer::state_mut(ed, origin).filter(|d| matches!(d.source, Source::Dir)) else {
        return;
    };
    let shown = |path: &Path| {
        path.parent()
            .is_some_and(|dir| dir == d.root || d.subtrees.iter().any(|(_, sub)| sub == dir))
    };
    let keys: Vec<Arc<str>> = results
        .into_iter()
        .filter(|path| shown(path))
        .filter_map(|path| buffer::key_in(d, path))
        .map(Arc::from)
        .collect();
    if let Some(marker) = op.marker {
        for key in &keys {
            d.set_mark(key, Some(marker));
        }
    }
    if let (Some(key), Some(point), Some(from)) = (keys.last().cloned(), point, current)
        && point.stayed(&from, &d.tree, op.kind == Kind::Move)
    {
        buffer::place_after_render(ed, view, origin, Spot::Result { key, from });
    }
}

fn summary(op: &Op, outcome: &Outcome) -> String {
    let n = op.items.len();
    let (one, many) = if op.kind == Kind::Mkdir {
        ("directory", "directories")
    } else {
        ("file", "files")
    };
    let files = |n: usize| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    };
    let mut s = if let Some((path, err)) = outcome.failed.first() {
        format!(
            "{}: {} of {n} failed ({}: {err})",
            op.kind.verb(),
            outcome.failed.len(),
            display_name(path)
        )
    } else if op.kind.deletes() {
        let dirs = outcome
            .done
            .iter()
            .filter(|&&i| seen(op, i).is_ok_and(|(id, _)| id.kind() == FileKind::Dir))
            .count();
        format!("{} {}", op.kind.done(), deletion_counts(outcome.done.len(), dirs))
    } else if outcome.junctions > 0 {
        let count = outcome.junctions;
        let noun = if count == 1 { "junction" } else { "junctions" };
        let symbolic = outcome.done.len() - count;
        if symbolic == 0 {
            format!("Created {count} {noun}")
        } else {
            format!("Symlinked {}, created {count} {noun}", files(symbolic))
        }
    } else {
        format!("{} {}", op.kind.done(), files(outcome.done.len()))
    };
    if outcome.skipped > 0 {
        s.push_str(&format!(", {} skipped", outcome.skipped));
    }
    if outcome.kept_members > 0 {
        s.push_str(&format!(", kept {}", files(outcome.kept_members)));
    }
    if outcome.stopped {
        s.push_str(", stopped");
        if let Some(path) = &outcome.incomplete {
            s.push_str(&format!("; {} is incomplete", short_name(path)));
        }
    }
    s
}

fn show_log(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(buf) = ed.buffers.find(LOG_KIND, LOG_BUFFER) else {
        return;
    };
    let text = log_text(ed);
    ed.flush(buf);
    let len = ed.buffers.get(buf).map_or(0, |b| b.text().len());
    if let Err(err) = cx
        .edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(0..len, &text))
    {
        tracing::debug!(target: "ned_dir", "the operations log is not writable: {err}");
    }
}

fn log_text(ed: &Editor) -> String {
    let Some(q) = ed.ext.get::<Queue>() else {
        return String::new();
    };
    let mut text = String::new();
    for l in &q.log {
        text.push_str(&format!("{:>3} {}: {}\n", l.id, l.label, l.state));
        for detail in &l.details {
            text.push_str(&format!("      {detail}\n"));
        }
    }
    text
}

fn dwim_target(ed: &Editor, inv: &Invocation, here: &Path) -> PathBuf {
    let windows = ed
        .frames
        .get(inv.frame)
        .and_then(|f| f.tab())
        .map(|t| t.windows())
        .unwrap_or_default();
    let at = windows.iter().position(|v| *v == inv.view).unwrap_or(0);
    windows
        .iter()
        .cycle()
        .skip(at + 1)
        .take(windows.len().saturating_sub(1))
        .filter_map(|v| ed.views.get(*v))
        .find_map(|v| {
            buffer::state(ed, v.buffer)
                .filter(|d| d.is_dir_listing())
                .map(|d| d.root.clone())
        })
        .unwrap_or_else(|| here.to_path_buf())
}

pub(crate) fn describe(files: &[Arc<Entry>]) -> String {
    match files {
        [one] => display_path(Path::new(&one.ls.name)),
        many => format!("* [{} files]", many.len()),
    }
}

/// `into_dir` records a trailing separator even when the directory doesn't exist.
struct Target {
    path: PathBuf,
    into_dir: bool,
}

pub(crate) const TARGET_HISTORY: &str = "dired-target";

async fn read_file(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: String,
    start: &Path,
    dir_only: bool,
) -> Result<(PathBuf, bool), CmdError> {
    let spec = ArgSpec::File {
        prompt: Arc::from(prompt),
        must_exist: false,
        dir_only,
    };
    let path = match ask_file_in(core, Asker::of(inv), &spec, start, TARGET_HISTORY).await? {
        ArgValue::Path(p) if !p.as_os_str().is_empty() => p,
        ArgValue::Text(t) if !t.is_empty() => expand(start, &t),
        _ => return Err(CmdError::user("No file name given")),
    };
    Ok(destination(&path))
}

/// Collecting path components drops the trailing separator.
fn destination(path: &Path) -> (PathBuf, bool) {
    let into_dir = ned_platform::path::Style::HOST.ends_with_separator(path);
    let path = ned_platform::path::into_shown(path.components().collect());
    (path, into_dir)
}

async fn read_target(
    core: &AsyncCx,
    inv: &Invocation,
    verb: &str,
    files: &[Arc<Entry>],
    default: &Path,
) -> Result<Target, CmdError> {
    let word = if matches!(verb, "Symlink" | "Hardlink") {
        "from"
    } else {
        "to"
    };
    let prompt = format!("{verb} {} {word}: ", describe(files));
    let (path, into_dir) = read_file(core, inv, prompt, default, false).await?;
    Ok(Target { path, into_dir })
}

/// A missing target ending in a separator accepts only a single directory.
async fn items_to(
    core: &AsyncCx,
    kind: Kind,
    files: &[Arc<Entry>],
    target: &Target,
) -> Result<Vec<Item>, CmdError> {
    let vfs = core.services().vfs.clone();
    let path = &target.path;
    let mut is_dir = vfs.stat(path).await.is_ok_and(|s| s.kind == FileKind::Dir);
    // A case-only rename must not move the directory into itself.
    if is_dir
        && kind == Kind::Move
        && !target.into_dir
        && let [file] = files
        && file.is_dir
        && differs_in_case(&file.path, path)
        && conflict(&*vfs, &file.path, path).await == Some(Conflict::CaseChange)
    {
        is_dir = false;
    }
    if !is_dir && files.len() > 1 {
        return Err(CmdError::user(format!(
            "Target must be a directory: {}",
            display_path(path)
        )));
    }
    if !is_dir && target.into_dir && files.iter().any(|f| !f.is_dir) {
        return Err(CmdError::user(format!(
            "{}: Target directory does not exist: {}",
            kind.verb(),
            ned_platform::path::Style::HOST.with_trailing_separator(display_path(path))
        )));
    }
    Ok(files
        .iter()
        .map(|f| Item {
            from: f.path.clone(),
            to: Some(if is_dir {
                path.join(f.path.file_name().unwrap_or_default())
            } else {
                path.clone()
            }),
        })
        .collect())
}

async fn copy_or_move(core: AsyncCx, inv: Invocation, kind: Kind) -> CmdResult {
    let (buf, files, default) = core.update(|cx| {
        let (buf, files) = marks::chosen(cx, &inv)?;
        let ed = cx.editor();
        let root = buffer::state(ed, buf).map(|d| d.root.clone()).unwrap_or_default();
        let here = files
            .first()
            .and_then(|f| f.path.parent())
            .filter(|dir| files.iter().all(|f| f.path.parent() == Some(*dir)))
            .unwrap_or(&root);
        let default = dwim_target(ed, &inv, here);
        Ok::<_, CmdError>((buf, files, default))
    })??;
    let verb = match (kind, files.len()) {
        (Kind::Copy, _) => "Copy",
        (Kind::Symlink, _) => "Symlink",
        (Kind::RelativeSymlink, _) => "RelSymLink",
        (Kind::Hardlink, _) => "Hardlink",
        (_, 1) => "Rename",
        _ => "Move",
    };
    let marker = match kind {
        Kind::Copy => Some(marks::COPIED),
        Kind::Hardlink => Some('H'),
        Kind::Symlink => Some('Y'),
        Kind::RelativeSymlink => Some('S'),
        _ => None,
    };
    let target = read_target(&core, &inv, verb, &files, &default).await?;
    let shown = display_path(&target.path);
    if kind.is_windows_symlink() {
        core.update(|cx| {
            cx.editor().message(format!(
                "{verb}: checking {shown} (\\[keyboard.quit_dwim] to stop)"
            ))
        })?;
    }
    let lookup = items_to(&core, kind, &files, &target);
    let items = if kind == Kind::Move {
        let notice = format!("{verb}: checking {shown}");
        let activity = ned_core::redisplay::modeline::RunningActivity::begin(&core, "dir", notice)?;
        activity.wait(&inv, lookup).await??
    } else {
        cancellable(&inv.cancel, lookup).await??
    };
    let label = format!("{} {} to {shown}", kind.verb(), describe(&files));
    inv.cancel.check()?;
    core.update(|cx| {
        enqueue(
            cx,
            Op {
                view: Some(inv.view),
                marker,
                sources: files,
                ..Op::new(kind, items, Some(buf), label)
            },
        )
    })?;
    Ok(())
}

fn copy(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(copy_or_move(core, inv, Kind::Copy))
}

fn rename(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(copy_or_move(core, inv, Kind::Move))
}

fn hardlink(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(copy_or_move(core, inv, Kind::Hardlink))
}

fn symlink(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(copy_or_move(core, inv, Kind::Symlink))
}

fn relsymlink(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(copy_or_move(core, inv, Kind::RelativeSymlink))
}

fn deletion_counts(total: usize, dirs: usize) -> String {
    use crate::look::counted;

    match (total - dirs, dirs) {
        (n, 0) => counted(n, "file", "files"),
        (0, n) => counted(n, "directory", "directories"),
        (n, m) => format!(
            "{}, {}",
            counted(n, "file", "files"),
            counted(m, "directory", "directories")
        ),
    }
}

async fn delete_files(
    core: &AsyncCx,
    inv: &Invocation,
    buf: BufferId,
    files: Vec<Arc<Entry>>,
    flag: &str,
) -> CmdResult {
    // A link to a directory removes only the link.
    let dirs = files.iter().filter(|f| f.ls.kind == FileType::Dir).count();
    // A single flagged entry can be several directories below point, with a namesake nearby.
    let root = core
        .read(|r| buffer::state(r.editor(), buf).map(|d| d.root.clone()))?
        .unwrap_or_default();
    let name = |file: &Entry| match file.path.strip_prefix(&root) {
        Ok(path) if !path.as_os_str().is_empty() => display_path(path),
        _ => display_path(&file.path),
    };
    let what = match files.as_slice() {
        [one] if dirs == 1 => format!("directory {} and its contents", name(one)),
        [one] => name(one),
        many => {
            let mut names = String::new();
            for file in many {
                if !names.is_empty() {
                    names.push_str(", ");
                }
                names.push_str(&name(file));
                if unicode_width::UnicodeWidthStr::width(names.as_str()) > 48 {
                    let first = short_name(&many[0].path);
                    names = format!("{first} … {}", short_name(&many[many.len() - 1].path));
                    break;
                }
            }
            format!("{flag} [{}] {names}", deletion_counts(files.len(), dirs))
        }
    };
    // `dir.delete_by_moving_to_trash` alone decides. A prefix cannot override it.
    let trash = core.read(|r| opt(r.editor(), TRASH, buf, inv.view))?;
    let (verb, kind) = if trash {
        ("Trash", Kind::Trash)
    } else {
        ("Delete", Kind::Delete)
    };
    // A typed-ahead yes may already be waiting while the host checks file identities.
    let request = Rc::new(DeleteRequest {
        files,
        blocked_by: OnceCell::new(),
    });
    core.update(|cx| {
        cx.gate().keep_until_prompt(inv.id);
        let checking = &mut cx.editor().ext.get_or_default::<Queue>().checking;
        checking.retain(|held| held.strong_count() > 0);
        checking.push(Rc::downgrade(&request));
    })?;
    let vfs = core.services().vfs.clone();
    let notice = format!("{verb}: checking {what}");
    let activity = ned_core::redisplay::modeline::RunningActivity::begin(core, "dir", notice)?;
    let seen = activity
        .wait(inv, look_up(&*vfs, &request.files))
        .await?
        .map_err(|err| CmdError::user(format!("{verb} {what}: {}", ned_core::files::io_reason(&err))))?;
    drop(activity);
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(format!("{verb} {what}? ")),
    };
    // If every entry was refused, the queue only reports the failures.
    if seen.iter().any(Result::is_ok)
        && !matches!(
            ask(core, Asker::of(inv), &spec, None).await?,
            ArgValue::Bool(true)
        )
    {
        core.update(|cx| cx.editor().message("(No deletions performed)"))?;
        return Ok(());
    }
    if let Some(reason) = request.blocked_by.get() {
        return Err(CmdError::user(format!("{what} not deleted because {reason}")));
    }
    let items = request
        .files
        .iter()
        .map(|f| Item {
            from: f.path.clone(),
            to: None,
        })
        .collect();
    core.update(|cx| {
        enqueue(
            cx,
            Op {
                view: Some(inv.view),
                sources: request.files.clone(),
                seen,
                ..Op::new(kind, items, Some(buf), format!("{verb} {what}"))
            },
        )
    })?;
    Ok(())
}

fn delete(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, files) = core.update(|cx| marks::chosen(cx, &inv))??;
        delete_files(&core, &inv, buf, files, "*").await
    })
}

fn flagged_delete(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, files) = core.update(|cx| {
            let (buf, _) = here(cx, &inv)?;
            Ok::<_, CmdError>((buf, marks::marked_in(cx.editor(), buf, FLAGGED)))
        })??;
        if files.is_empty() {
            core.update(|cx| cx.editor().message("(No deletions requested)"))?;
            return Ok(());
        }
        delete_files(&core, &inv, buf, files, "D").await
    })
}

fn creation_dir(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(BufferId, PathBuf), CmdError> {
    let (buf, at) = here(cx, inv)?;
    let ed = cx.editor();
    let dir = buffer::entry_at(ed, buf, at)
        .filter(|(_, tag)| !tag.entry.is_dots())
        .and_then(|(_, tag)| tag.entry.path.parent().map(Path::to_owned))
        .or_else(|| buffer::state(ed, buf).map(|d| d.root.clone()))
        .ok_or_else(buffer::not_listing)?;
    Ok((buf, dir))
}

fn create_directory(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, root) = core.update(|cx| creation_dir(cx, &inv))??;
        let (path, _) = read_file(&core, &inv, "Create directory: ".to_owned(), &root, true).await?;
        let label = format!("Create directory {}", display_path(&path));
        core.update(|cx| {
            enqueue(
                cx,
                Op {
                    view: Some(inv.view),
                    ..Op::new(Kind::Mkdir, vec![Item { from: path, to: None }], Some(buf), label)
                },
            )
        })?;
        Ok(())
    })
}

fn create_file(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, root) = core.update(|cx| creation_dir(cx, &inv))??;
        let (path, into_dir) = read_file(&core, &inv, "Create empty file: ".to_owned(), &root, false).await?;
        let vfs = core.services().vfs.clone();
        let create = async {
            if into_dir {
                return Err(io::ErrorKind::IsADirectory.into());
            }
            if let Some(parent) = path.parent() {
                vfs.create_dir_all(parent).await?;
            }
            vfs.create_file(&path).await
        };
        create.await.map_err(|err| {
            let shown = display_path(&path);
            if err.kind() == io::ErrorKind::AlreadyExists {
                CmdError::user(format!("{shown} already exists"))
            } else {
                CmdError::user(format!("Cannot create {shown}: {err}"))
            }
        })?;
        core.update(|cx| {
            let made: Vec<PathBuf> = path
                .parent()
                .into_iter()
                .map(Path::to_path_buf)
                .chain([root.clone()])
                .collect();
            refresh_dirs(cx, &made, &[]);
            let shown = shown_in(&root, &path);
            let key = buffer::state(cx.editor(), buf).and_then(|d| buffer::key_in(d, &shown));
            if let Some(key) = key {
                buffer::place_later(cx, inv.view, buf, Spot::Entry(Arc::from(key)));
            }
            cx.editor().message(format!("Created {}", display_path(&path)));
        })?;
        Ok(())
    })
}

fn shown_in(root: &Path, path: &Path) -> PathBuf {
    let Ok(rel) = path.strip_prefix(root) else {
        return path.to_path_buf();
    };
    rel.components()
        .next()
        .map_or_else(|| path.to_path_buf(), |first| root.join(first))
}

fn duplicate_component(name: &OsStr, n: usize) -> Option<OsString> {
    if let Some(name) = name.to_str() {
        return Some(duplicate_name(name, n).into());
    }
    // The placeholders used for undecodable bytes may be longer than the
    // bytes they represent. Check the actual name before shortening it.
    let raw = ned_platform::path::edit_name(name, |s| Some(copy_name(s, n, usize::MAX)))?;
    if raw.len() <= 255 {
        return Some(raw);
    }
    ned_platform::path::edit_name(name, |s| Some(duplicate_name(s, n)))
}

pub fn duplicate_name(name: &str, n: usize) -> String {
    copy_name(name, n, 255)
}

fn copy_name(name: &str, n: usize, limit: usize) -> String {
    use ned_platform::path::name_units;

    let suffix = match n {
        1 => "_copy".to_owned(),
        n => format!("_copy{n}"),
    };
    let (base, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    let base = strip_copy_suffix(base);
    let room = limit - suffix.len();
    if base.len() + ext.len() <= room {
        return format!("{base}{suffix}{ext}");
    }
    // Preserve the extension if it leaves room for a stem. Otherwise
    // shorten the whole name, keeping the counter intact in either case.
    let ext_len: usize = ext.chars().map(name_units).sum();
    let (base, ext, mut left) = if ext_len + base.chars().next().map_or(0, name_units) <= room {
        (base, ext, room - ext_len)
    } else {
        (name, "", room)
    };
    for (i, c) in base.char_indices() {
        let Some(rest) = left.checked_sub(name_units(c)) else {
            return format!("{}{suffix}{ext}", &base[..i]);
        };
        left = rest;
    }
    format!("{base}{suffix}{ext}")
}

fn strip_copy_suffix(base: &str) -> &str {
    if let Some(at) = base.rfind("_copy") {
        let rest = &base[at + "_copy".len()..];
        if rest.chars().all(|c| c.is_ascii_digit()) {
            return &base[..at];
        }
    }
    base
}

fn duplicates(files: &[PathBuf], listings: &[(PathBuf, Vec<DirEntry>)], cancel: &CancelToken) -> Vec<Item> {
    let mut taken: FxHashSet<(&Path, OsString)> = listings
        .iter()
        .flat_map(|(dir, entries)| entries.iter().map(move |e| (dir.as_path(), e.name.clone())))
        .take_while(|_| !cancel.is_cancelled())
        .collect();
    let mut items = Vec::with_capacity(files.len());
    for from in files {
        if cancel.is_cancelled() {
            break;
        }
        let (Some(dir), Some(name)) = (from.parent(), from.file_name()) else {
            continue;
        };
        let free = (1..)
            .take_while(|_| !cancel.is_cancelled())
            .filter_map(|n| duplicate_component(name, n))
            .find(|candidate| !taken.contains(&(dir, candidate.clone())));
        if let Some(free) = free {
            items.push(Item {
                from: from.clone(),
                to: Some(dir.join(&free)),
            });
            taken.insert((dir, free));
        }
    }
    items
}

async fn duplicate_items(core: &AsyncCx, items: &[Item], cancel: &CancelToken) -> io::Result<Vec<Item>> {
    let paths: Vec<_> = items.iter().map(|item| item.from.clone()).collect();
    let mut dirs: Vec<PathBuf> = paths
        .iter()
        .filter_map(|p| p.parent().map(Path::to_owned))
        .collect();
    dirs.sort();
    dirs.dedup();
    let mut listings = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let entries = core.services().vfs.list_dir(&dir).await?;
        listings.push((dir, entries));
    }
    core.services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |token| {
            duplicates(&paths, &listings, token)
        })
        .await
        .map_err(|_| io::ErrorKind::Interrupted.into())
}

fn duplicate(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (buf, files) = marks::chosen(cx, &inv)?;
            let n = files.len();
            let label = format!("Duplicate {}", describe(&files));
            let items = files
                .iter()
                .map(|f| Item {
                    from: f.path.clone(),
                    to: None,
                })
                .collect();
            inv.cancel.check()?;
            enqueue(
                cx,
                Op {
                    view: Some(inv.view),
                    message: Some(format!("Duplicated {n} item(s).")),
                    duplicates: true,
                    sources: files,
                    ..Op::new(Kind::Copy, items, Some(buf), label)
                },
            );
            Ok(())
        })?
    })
}

fn ops_cancel(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let n = cancel_all(cx);
            if let Some(r) = cx.editor().ext.get::<Queue>().and_then(|q| q.running.as_ref()) {
                let item = r.current.as_ref().map_or_else(String::new, |(path, count)| {
                    let name = step_name(display_path(path), *count);
                    format!(" {name}")
                });
                let text = format!(
                    "Stopping {}{item} ({} queued operations cancelled)",
                    r.kind.verb(),
                    n - 1
                );
                WorkerActivity::announce(cx.editor(), &text, None);
                return;
            }
            cx.editor().message(match n {
                0 => "No file operations to cancel".to_owned(),
                1 => "Cancelled 1 file operation".to_owned(),
                n => format!("Cancelled {n} file operations"),
            });
        })?;
        Ok(())
    })
}

fn ops_log(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let ed = cx.editor();
            // Opening the log acknowledges the failure shown in the mode line.
            if let Some(q) = ed.ext.get_mut::<Queue>() {
                q.result = None;
            }
            indicate(ed);
            let ed = cx.editor();
            let buf = match ed.buffers.find(LOG_KIND, LOG_BUFFER) {
                Some(b) => b,
                None => ed.create_buffer(
                    BufferSpec::new(LOG_BUFFER, BufferKind::Special)
                        .tool(LOG_KIND)
                        .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS),
                ),
            };
            show_log(cx);
            ned_core::list::target::show(cx, buf, Visit::Other).map(drop)
        })?
    })
}

ned_core::declare_options! {
    /// Move entries to the trash with `\<dir>\[dir.delete]`, `\[dir.do_flagged_delete]` and
    /// `\<actions:file>\[act.delete_file]`. Off by default, so confirmed deletions are permanent.
    /// When enabled, ned uses the Recycle Bin on Windows, the Trash on macOS and the freedesktop
    /// trash on Linux and other Unix systems. Remote files go to the host's trash. If the move
    /// fails, ned reports the error and never falls back to permanent deletion.
    pub TRASH: bool = "dir.delete_by_moving_to_trash", default false, scopes GLOBAL, flags PERSIST,
        example true;
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.copy",
                "Copy the visible marked entries or the entry at point. Choose an existing directory \
                 for multiple entries. For one entry, you can also give a new name.",
                copy,
            ),
            (
                "dir.rename",
                "Rename or move the visible marked entries or the entry at point. For multiple entries, \
                 choose an existing directory.",
                rename,
            ),
            (
                "dir.hardlink",
                "In a directory listing (`dir.open`): make hard links of the marked files (or the file at point) in a \
                 directory or a name.",
                hardlink,
            ),
            (
                "dir.symlink",
                &format!(
                    "In a directory listing (`dir.open`): make symbolic links to the marked files (or the file at point), \
                 absolute.\n\n{SYMLINK_HELP}"
                ),
                symlink,
            ),
            (
                "dir.relsymlink",
                &format!(
                    "In a directory listing (`dir.open`): make symbolic links to the marked files (or the file at point), \
                 relative to the link.\n\n{SYMLINK_HELP}"
                ),
                relsymlink,
            ),
            (
                "dir.delete",
                "Delete the visible marked entries or the entry at point after confirmation. \
                 Deletion is permanent unless `dir.delete_by_moving_to_trash` is on.",
                delete,
            ),
            (
                "dir.do_flagged_delete",
                "Delete the visible entries flagged D after confirmation. Deletion is permanent \
                 unless `dir.delete_by_moving_to_trash` is on.",
                flagged_delete,
            ),
            (
                "dir.create_directory",
                "In a directory listing (`dir.open`): create a directory and its missing parents.",
                create_directory,
            ),
            (
                "dir.create_file",
                "In a directory listing (`dir.open`): create an empty file and its missing parent directories.",
                create_file,
            ),
            (
                "dir.duplicate",
                "In a directory listing (`dir.open`): copy the marked files (or the file at point) beside themselves.",
                duplicate,
            ),
        ],
    )?;
    buffer::define(
        reg,
        StaticPlace::Anywhere,
        &[
            (
                "dir.ops_cancel",
                "Stop the running file operation and drop the queued ones.",
                ops_cancel,
            ),
            ("dir.ops_log", "Show the log of file operations.", ops_log),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backslash_marks_a_volume_directory_only_on_windows() {
        let name = r"\\?\Volume{00000000-0000-0000-0000-000000000001}\new\";
        let (path, into_dir) = destination(Path::new(name));
        if ned_platform::RUNNING_ON_WINDOWS {
            assert!(into_dir);
            assert_eq!(path.as_os_str(), name.trim_end_matches('\\'));
        } else {
            assert!(!into_dir);
            assert_eq!(path.as_os_str(), name);
        }
    }

    #[test]
    fn links_across_hosts_leave_the_destination_alone() {
        use ned_app::headless::{Harness, HarnessOpts};

        let mut h = Harness::new(HarnessOpts {
            files: vec![("keep".into(), "original".into())],
            ..HarnessOpts::default()
        })
        .unwrap();
        let local = h.path("keep");
        h.run("link across hosts", move |core| async move {
            let mut tools = Tools::of(&core, &CancelToken::detached());
            tools.vfs = Arc::new(ned_platform::fs::LocalVfs::new(tools.cpu.clone()));
            let a = Path::new("/ssh:a:/src/file");
            let b = Path::new("/ssh:b:/src/link");
            let before = approval(&*tools.vfs, &local).await.unwrap();
            for kind in [Kind::Symlink, Kind::RelativeSymlink] {
                for (from, to) in [(a, local.as_path()), (local.as_path(), a), (a, b)] {
                    let item = Item {
                        from: from.to_owned(),
                        to: Some(to.to_owned()),
                    };
                    let op = Op::new(kind, vec![item], None, String::new());
                    let approved = (to == local).then_some(&before);
                    let result = symlink_item(&core, &tools, &op, 0, to, approved).await;
                    assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::CrossesDevices));
                }
            }
        })
        .expect("link checks finished");
        assert_eq!(h.fixture().read("keep").as_deref(), Some("original"));
    }

    #[test]
    fn a_link_or_copy_onto_its_own_path_is_refused() {
        let item = Item {
            from: PathBuf::from("/d/a.txt"),
            to: Some(PathBuf::from("/d/a.txt")),
        };
        for kind in [
            Kind::Copy,
            Kind::Move,
            Kind::Symlink,
            Kind::RelativeSymlink,
            Kind::Hardlink,
        ] {
            let note = refused(kind, &item).expect("refused");
            assert!(note.contains("to same file: /d/a.txt"), "{note}");
        }
        assert_eq!(
            refused(Kind::Symlink, &item).as_deref(),
            Some("Cannot symlink to same file: /d/a.txt")
        );
        let elsewhere = Item {
            to: Some(PathBuf::from("/d/sub/a.txt")),
            ..item
        };
        assert_eq!(refused(Kind::Symlink, &elsewhere), None);
    }

    #[test]
    fn external_attributes_keep_contiguous_hosts_together() {
        for kind in [Kind::Touch, Kind::Chown, Kind::Chgrp] {
            let items = [
                "/local",
                "/ssh:a:/one",
                "/ssh:a:/two",
                "/ssh:b:/three",
                "/ssh:a:/four",
            ]
            .into_iter()
            .map(|from| Item {
                from: from.into(),
                to: None,
            })
            .collect();
            assert_eq!(
                steps(&Op::new(kind, items, None, String::new())),
                [0..1, 1..3, 3..4, 4..5]
            );
        }
    }

    #[test]
    fn long_duplicate_names_keep_the_counter_and_an_extension_when_it_fits() {
        let name = format!("{}.txt", "a".repeat(251));
        assert_eq!(duplicate_name(&name, 1), format!("{}_copy.txt", "a".repeat(246)));
        assert_eq!(duplicate_name(&name, 2), format!("{}_copy2.txt", "a".repeat(245)));
        let name = format!("a.{}", "z".repeat(253));
        assert_eq!(duplicate_name(&name, 1), format!("a.{}_copy", "z".repeat(248)));
        let fit = 245 / ned_platform::path::name_units('山');
        let name = format!("{}.txt", "山".repeat(fit + 1));
        assert_eq!(
            duplicate_name(&name, 2),
            format!("{}_copy2.txt", "山".repeat(fit))
        );
    }

    #[test]
    fn duplicates_take_the_first_free_names() {
        let entry = |name: &str| DirEntry {
            name: OsString::from(name),
            stat: ned_platform::fs::Stat::default(),
            link_target: None,
        };
        let dir = PathBuf::from("/d");
        let listings = vec![(
            dir.clone(),
            vec![entry("a.txt"), entry("a_copy.txt"), entry("_copy"), entry("b")],
        )];
        let raw = ned_platform::test_tools::not_unicode;
        let files = [
            dir.join("a.txt"),
            dir.join("_copy"),
            dir.join("b"),
            dir.join(raw("caf", ".txt")),
        ];
        let to: Vec<Option<PathBuf>> = duplicates(&files, &listings, &CancelToken::never())
            .into_iter()
            .map(|i| i.to)
            .collect();
        assert_eq!(
            to,
            [
                Some(dir.join("a_copy2.txt")),
                Some(dir.join("_copy2")),
                Some(dir.join("b_copy")),
                Some(dir.join(raw("caf", "_copy.txt")))
            ]
        );
    }

    #[test]
    fn a_file_copied_or_moved_onto_itself_is_refused() {
        let item = |from: &str, to: &str| Item {
            from: PathBuf::from(from),
            to: Some(PathBuf::from(to)),
        };
        assert_eq!(
            refused(Kind::Move, &item("/d/keep", "/d/keep")).as_deref(),
            Some("Cannot move to same file: /d/keep")
        );
        assert!(refused(Kind::Copy, &item("/d/a", "/d/a")).is_some());
        assert_eq!(refused(Kind::Move, &item("/d/a", "/e/a")), None);
        assert_eq!(refused(Kind::Symlink, &item("/d/a", "/e/a")), None);
    }
}
