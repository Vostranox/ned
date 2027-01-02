// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Watch both the visited symlink and its target. Either can change independently.
//! Reload clean buffers and flag conflicts for edits or pending format changes.
//! Showing a file can reopen its host. Periodic polls only borrow a running relay.

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use futures_util::future::LocalBoxFuture;
use ned_base::{
    BufferId, CancelToken, Cancelled, DecorId, FaceId, Prio, TimerId, Version, ViewId, defer_drop,
};
use ned_platform::fs::ssh::{self, ConnectionKey, RemoteName};
use ned_platform::fs::{FileKind, Stat, Vfs};
use ned_platform::watch::sub::file_filter;
use ned_platform::watch::{ChangeKind, Depth, FsBatch, FsChange, WatchSpec, WatchSub};
use ned_text::{
    ChangeSet, DecorKind, DecorScope, Decoration, FringeBitmap, FringeItem, FringeSide, Gravity, Rgba, Text,
    TextMeta, VcsKind,
};
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use xxhash_rust::xxh3::xxh3_128;

use super::attribution::{self, Attribution};
use super::diff::FileChange;
use super::encoding::{FileForm, decode_again, raw_view};
use super::visit::{decode_git_text, raw_fits, read_text, shown};
use super::{FileBinding, conflict};
use crate::buffer::{Buffer, BufferFlags};
use crate::command::args::cancellable;
use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::edit::commit::commit_buffer;
use crate::edit::open_tx::{Caps, EditError, Origin, check_size};
use crate::editor::Editor;
use crate::event::kinds::EventKind;
use crate::face::spec::{ColorRef, FaceSpec};
use crate::option::opt;
use crate::prompt::notify::{Notification, notify};
use crate::redisplay::modeline::{ModeLineProcess, Span};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::TaskScope;
use crate::value::{Callback, Handle, Value};

pub const DEBOUNCE: Duration = Duration::from_millis(50);

/// The longest a change waits for its check while more keep coming.
const MAX_LATENCY: Duration = Duration::from_millis(250);

pub const REMOTE_POLL: Duration = Duration::from_secs(2);

/// Per queue. A stalled remote read must leave local checks free to run.
pub const MAX_CHECKS: usize = 2;

crate::declare_options! {
    /// Whether a buffer without edits of its own takes its file's changes on disk at once (on by default).
    /// Off, such a change shows the banner a modified buffer gets, and
    /// `\<changed-on-disk>\[file.conflict_take_disk]` takes it.
    pub AUTO_REVERT: bool = "file.auto_revert", default true, scopes GLOBAL | MODE | PROJECT | BUFFER,
        flags SAFE;
    /// Whether the lines a change of the file on disk touched are highlighted in yellow, fading over 1.5 s.
    /// It shows whoever wrote the file (git, an agent, another program) in every window of the buffer
    /// (face `file-reloaded`); lines taken out show only the fringe mark, which stays until the next save
    /// either way.
    pub RELOAD_HIGHLIGHT: bool = "file.reload_highlight", default true,
        scopes GLOBAL | MODE | PROJECT | BUFFER, flags SAFE;
}

pub const FADE: Duration = Duration::from_millis(1500);

/// The extra step removes the highlight.
pub const FADE_STEPS: usize = FADING_FACES.len() + 1;

/// Group nearby edits to keep each fade step within the 2 ms budget.
const MAX_MARKED: usize = 64;

/// FAT timestamps can hide a second write within two seconds.
const RACY: Duration = Duration::from_secs(2);

pub const CHANGED_ON_DISK: &str = "file.changed_on_disk";

pub const NAMESPACE: &str = "files";

pub const RELOADED_FACE: &str = "file-reloaded";

pub const FRINGE_FACE: &str = "file-reloaded-fringe";

const FADING_FACES: [&str; 12] = [
    "file-reloaded-fading-1",
    "file-reloaded-fading-2",
    "file-reloaded-fading-3",
    "file-reloaded-fading-4",
    "file-reloaded-fading-5",
    "file-reloaded-fading-6",
    "file-reloaded-fading-7",
    "file-reloaded-fading-8",
    "file-reloaded-fading-9",
    "file-reloaded-fading-10",
    "file-reloaded-fading-11",
    "file-reloaded-fading-12",
];

fn fade_alpha(step: usize) -> u8 {
    let left = FADE_STEPS.saturating_sub(step);
    u8::try_from(255 * left * left / (FADE_STEPS * FADE_STEPS)).unwrap_or(u8::MAX)
}

const HIGHLIGHT: Rgba = Rgba::rgb(0x46, 0x3e, 0x2a);

const FRINGE: Rgba = Rgba::rgb(0x9e, 0x95, 0xc7);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskChange {
    pub by: Attribution,
    /// The file's modification time, or the time of the check when unavailable.
    pub at: SystemTime,
    /// That time as the local time of day, read off the core.
    pub clock: Option<(u8, u8, u8)>,
}

impl DiskChange {
    pub fn describe(&self) -> String {
        match self.clock() {
            Some(clock) => format!("{} {clock}", self.by.label()),
            None => self.by.label().to_owned(),
        }
    }

    pub fn clock(&self) -> Option<String> {
        self.clock.map(|(h, m, s)| format!("{h:02}:{m:02}:{s:02}"))
    }
}

#[derive(Clone, Debug)]
pub struct Conflict {
    pub theirs: Text,
    pub form: FileForm,
    pub change: DiskChange,
    /// `theirs` is a raw view because the buffer was raw or the new bytes did not decode.
    pub raw: bool,
}

/// Dropping the buffer's sync cancels its outstanding checks.
#[derive(Debug)]
struct Checks(CancelToken);

impl Default for Checks {
    fn default() -> Self {
        Checks(CancelToken::detached())
    }
}

impl Drop for Checks {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// The file revision the buffer last loaded, saved or accepted.
/// A rewrite can keep both the length and the time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub(crate) stat: Option<(SystemTime, u64)>,
    pub(crate) fingerprint: Option<u128>,
}

impl FileStamp {
    fn new(stat: Option<&Stat>, fingerprint: Option<u128>) -> Self {
        Self {
            stat: stat.and_then(|s| Some((s.mtime?, s.len))),
            fingerprint,
        }
    }

    /// A conflict or deletion leaves this stamp in place until the buffer takes new bytes.
    pub fn of(buffer: &Buffer) -> Self {
        match buffer.ext.get::<FileSync>() {
            Some(sync) => sync.accepted,
            None => Self::new(buffer.file.as_ref().and_then(|file| file.stat.as_ref()), None),
        }
    }
}

/// A conflict updates `stat` and `fingerprint` but leaves `base` and `disk` at the last sync.
#[derive(Debug, Default)]
pub struct FileSync {
    /// Last synced text, used as the three-way merge base.
    pub(crate) base: Text,
    /// Original offsets when encoding converted line breaks or typing prevented
    /// the saved cleanup from entering the buffer's undo history.
    pub(super) draft_source: Option<(Version, Text)>,
    pub(crate) disk: FileForm,
    /// A raw base contains escapes and cannot supply text for a merge or restore.
    pub(crate) raw_base: bool,
    /// Metadata can be unavailable even after a successful read.
    pub(crate) stat: Option<Stat>,
    /// The unreadable revision already reported by the watcher.
    pub(super) unverified: Option<Stat>,
    /// xxh3-128 of the bytes at `stat`, used to skip decoding unchanged contents.
    pub(crate) fingerprint: Option<u128>,
    /// The buffer's copy can differ from the latest observation on disk.
    accepted: FileStamp,
    /// A deletion clears the stat and fingerprint, but the file is no longer new.
    pub(super) seen_on_disk: bool,
    /// Only the prefix read for a Git editor preview participates in its content check.
    pub(super) hash_prefix: Option<usize>,
    pub(crate) conflict: Option<Conflict>,
    pub(crate) reload: Option<DiskChange>,
    /// The version that put the raw bytes on display. Only that change may be amended on decode.
    pub(super) raw: Option<Version>,
    /// Pending format changes require a save even when the text is unchanged.
    pub(crate) meta_changed: bool,
    /// Checks wait for all saves to finish.
    pub(crate) saving: u32,
    /// A missing source can be the first report of a move still being verified.
    moving: u32,
    /// Invalidate missing-file results even before the watch reports a replacement.
    replacements: Cell<u64>,
    /// Recheck after the save if a report arrived during it.
    held: bool,
    /// Exclude recent saves by this buffer from external change attribution.
    pub(crate) own_claims: VecDeque<SystemTime>,
    path: PathBuf,
    fading: Vec<DecorId>,
    fringe: Vec<DecorId>,
    pub(crate) banner: Option<DecorId>,
    pub(crate) banner_keys: Option<crate::keymap::describe::BindingContext>,
    /// Invalidates pending fade steps on reload or save.
    pub(super) generation: u64,
    /// Reject older reads after another check, save, reload, revert or deletion settles.
    pub(super) observed: u64,
    /// Reports of new contents, including possible writes during a switch to polling.
    reports: Arc<AtomicU64>,
    /// Report count at the start of the last check that read bytes.
    reports_read: u64,
    watch: Option<Watched>,
    checks: Checks,
}

impl FileSync {
    fn defer_for_save(&mut self) -> bool {
        if self.saving == 0 {
            return false;
        }
        // A poll waits for the next visible tick. A held check would reopen the host after saving.
        self.held |= !ssh::polling();
        true
    }

    pub fn conflict(&self) -> Option<&Conflict> {
        self.conflict.as_ref()
    }

    pub fn last_reload(&self) -> Option<DiskChange> {
        self.reload
    }

    pub(crate) fn follows(&self, path: &Path) -> bool {
        self.path == path
    }

    /// A read can succeed without metadata, so a fingerprint alone proves presence.
    pub(crate) fn not_on_disk(&self) -> bool {
        self.stat.is_none() && self.fingerprint.is_none()
    }

    /// The file's own encoding, BOM and line ending while the buffer has others that wait for a save.
    pub(crate) fn file_meta(&self) -> Option<TextMeta> {
        self.meta_changed.then_some(self.disk_meta())
    }

    /// A concurrent check can stand in for this read only if it verified the same revision.
    pub(super) fn verified(&self, stat: Option<&Stat>, hash: Option<u128>) -> bool {
        self.unverified.is_none() && self.stat.as_ref() == stat && self.fingerprint == hash && !self.unread()
    }

    /// Count a possible write during a switch to polling just like a named write.
    /// It stays unread until a check that started afterwards reads the bytes.
    pub(super) fn report_count(&self) -> u64 {
        if let Some(watch) = &self.watch {
            for sub in &watch.subs {
                if sub.take_missed_writes() {
                    self.reports.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.reports.load(Ordering::Relaxed)
    }

    /// A writer can restore the old timestamp after changing the bytes.
    /// Whether a watch reported new contents that no check has read. Matching metadata prove nothing then.
    pub(crate) fn unread(&self) -> bool {
        self.report_count() != self.reports_read
    }

    pub fn is_raw(&self) -> bool {
        self.raw.is_some()
    }

    pub fn base(&self) -> &Text {
        &self.base
    }

    /// Map disk lines from the draft that supplied them. Trimming line ends and
    /// fixing the final break leave the start of each surviving line intact.
    /// The exact saved text for notifications and merges is always `base`.
    pub fn saved_source(&self, b: &Buffer) -> Option<(Version, &Text)> {
        if let Some((version, draft)) = &self.draft_source {
            return Some((*version, draft));
        }
        Some((b.saved_version()?, &self.base))
    }

    pub fn disk_meta(&self) -> TextMeta {
        self.disk.meta
    }

    pub fn fingerprint(&self) -> Option<u128> {
        self.fingerprint
    }

    /// Whether a fresh read would use bytes the buffer declined or has yet to accept.
    pub fn disk_differs(&self) -> bool {
        self.fingerprint.is_some() && self.fingerprint != self.accepted.fingerprint
    }
}

pub async fn fingerprint_of(core: &AsyncCx, path: &Path) -> io::Result<u128> {
    let sv = core.services();
    let (bytes, _) = read_text(&*sv.vfs, path, false).await?;
    let hashing = sv.cpu.run(Prio::Interactive, CancelToken::detached(), move |_| {
        xxh3_128(&bytes)
    });
    hashing.await.map_err(|_| io::ErrorKind::Interrupted.into())
}

pub fn state(ed: &Editor, buffer: BufferId) -> Option<&FileSync> {
    ed.buffers.get(buffer)?.ext.get::<FileSync>()
}

pub(crate) struct Synced {
    pub(crate) text: Text,
    pub(crate) form: FileForm,
    pub(crate) stat: Option<Stat>,
    pub(crate) hash: Option<u128>,
}

pub(crate) fn loaded(cx: &mut Cx<'_>, buffer: BufferId, synced: Synced, raw: bool) {
    date_save(cx.editor(), buffer, synced.stat.as_ref());
    let Some((path, target)) = watched_names(cx.editor(), buffer) else {
        return;
    };
    if let Some(b) = cx.editor().buffers.get_mut(buffer) {
        let path = b.file.as_ref().map(|f| f.path.clone()).unwrap_or_default();
        let raw = raw.then_some(b.version());
        b.ext.insert(FileSync {
            accepted: FileStamp::new(synced.stat.as_ref(), synced.hash),
            base: synced.text,
            disk: synced.form,
            meta_changed: b.form.meta != synced.form.meta,
            raw,
            path,
            ..FileSync::default()
        });
    }
    record_stat(cx, buffer, synced.stat, synced.hash);
    let watch = watch(cx, buffer, &path, target.as_deref());
    if let Some(sync) = sync_mut(cx.editor(), buffer) {
        sync.watch = watch;
    }
}

/// Watch the visited name and, locally, its target too. Poll the visited name on a host so a switch
/// to a different target changes the metadata we see.
fn watched_names(ed: &Editor, buffer: BufferId) -> Option<(PathBuf, Option<PathBuf>)> {
    let FileBinding { path, canonical, .. } = ed.buffers.get(buffer)?.file.as_ref()?;
    if ned_platform::fs::ssh::is_remote(path) {
        return Some((path.clone(), None));
    }
    Some((path.clone(), canonical.clone().filter(|real| real != path)))
}

pub(crate) fn save_started(ed: &mut Editor, buffer: BufferId, claimed: SystemTime) {
    if let Some(sync) = sync_mut(ed, buffer) {
        sync.saving += 1;
        let window = 2 * attribution::CLAIM_WINDOW;
        while sync
            .own_claims
            .front()
            .is_some_and(|at| claimed.duration_since(*at).is_ok_and(|age| age > window))
        {
            sync.own_claims.pop_front();
        }
        sync.own_claims.push_back(claimed);
    }
}

/// Even a failed save must release any check deferred during the write.
pub(crate) fn save_ended(cx: &mut Cx<'_>, buffer: BufferId, synced: Option<Synced>) {
    let ed = cx.editor();
    let moved = moved_to_another_file(ed, buffer);
    let names = watched_names(ed, buffer);
    let Some(sync) = sync_mut(ed, buffer) else {
        if let Some(synced) = synced {
            loaded(cx, buffer, synced, false);
        }
        return;
    };
    let held = std::mem::take(&mut sync.held);
    if let Some(synced) = synced {
        if let Some(moved) = moved {
            sync.path = moved;
        }
        // After the first save, narrow the draft's watch to the spelling on disk.
        let created = ned_platform::RUNNING_ON_MACOS && sync.not_on_disk();
        let watched = sync.watch.as_ref().map(|w| (&w.path, w.target.as_ref()));
        if let Some((path, target)) =
            names.filter(|(path, target)| created || Some((path, target.as_ref())) != watched)
        {
            sync.watch = None;
            let watch = watch(cx, buffer, &path, target.as_deref());
            if let Some(sync) = sync_mut(cx.editor(), buffer) {
                sync.watch = watch;
            }
        }
        resynced(cx, buffer, synced);
    }
    if let Some(sync) = sync_mut(cx.editor(), buffer) {
        sync.saving = sync.saving.saturating_sub(1);
    }
    if held {
        requeue(cx, buffer);
    }
}

#[derive(Default)]
struct DirectoryMoves(FxHashMap<PathBuf, CancelToken>);

pub(super) fn directory_move(ed: &Editor, buffer: BufferId) -> Option<CancelToken> {
    let moves = ed.ext.get::<DirectoryMoves>()?;
    let file = ed.buffers.get(buffer)?.file.as_ref()?;
    let path = file.canonical.as_deref().unwrap_or(&file.path);
    moves
        .0
        .iter()
        .find_map(|(dir, done)| ned_platform::path::below(path, dir).map(|_| done.clone()))
}

/// Include visits that start while an external command is moving the directory.
/// Saves need the result before choosing a name. A failed move leaves the old watches in place.
pub fn moving_directory(cx: &mut Cx<'_>, dir: &Path) -> Result<crate::runtime::waits::EntryGuard, CmdError> {
    let moves = &mut cx.editor().ext.get_or_default::<DirectoryMoves>().0;
    if moves.keys().any(|other| {
        ned_platform::path::below(dir, other).is_some() || ned_platform::path::below(other, dir).is_some()
    }) {
        return Err(CmdError::user("This directory is already moving"));
    }
    let dir = dir.to_owned();
    moves.insert(dir.clone(), CancelToken::detached());
    Ok(crate::runtime::waits::EntryGuard::new(cx, move |cx| {
        let ed = cx.editor();
        if let Some(done) = ed.ext.get_or_default::<DirectoryMoves>().0.remove(&dir) {
            done.cancel();
        }
        let remaining: Vec<_> = ed
            .buffers
            .iter()
            .filter_map(|(id, b)| {
                let file = b.file.as_ref()?;
                ned_platform::path::below(file.canonical.as_deref().unwrap_or(&file.path), &dir).map(|_| id)
            })
            .collect();
        for id in remaining {
            requeue(cx, id);
        }
    }))
}

/// Keep watching for edits during a move. If the visit stays put, check for a real deletion.
pub fn moving(cx: &mut Cx<'_>, path: &Path) -> Option<crate::runtime::waits::EntryGuard> {
    let ed = cx.editor();
    let buffer = ed.buffers.visiting(path)?;
    sync_mut(ed, buffer).filter(|s| s.follows(path))?.moving += 1;
    let path = path.to_owned();
    Some(crate::runtime::waits::EntryGuard::new(cx, move |cx| {
        if let Some(sync) = sync_mut(cx.editor(), buffer).filter(|s| s.follows(&path)) {
            sync.moving = sync.moving.saturating_sub(1);
            if sync.moving == 0 {
                requeue(cx, buffer);
            }
        }
    }))
}

/// A rename preserves the bytes and stamps. Only the path and watches move.
pub(crate) fn renamed(cx: &mut Cx<'_>, buffer: BufferId, path: &Path) {
    let Some(sync) = sync_mut(cx.editor(), buffer) else {
        return;
    };
    sync.generation += 1;
    sync.moving = 0;
    sync.path = path.to_path_buf();
    sync.watch = None;
    let watch = watch(cx, buffer, path, None);
    if let Some(sync) = sync_mut(cx.editor(), buffer) {
        sync.watch = watch;
    }
}

fn moved_to_another_file(ed: &Editor, buffer: BufferId) -> Option<PathBuf> {
    let b = ed.buffers.get(buffer)?;
    let started = &b.ext.get::<FileSync>()?.path;
    let path = &b.file.as_ref()?.path;
    (path != started).then(|| path.clone())
}

pub(crate) fn resynced(cx: &mut Cx<'_>, buffer: BufferId, synced: Synced) {
    let ed = cx.editor();
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let Some(sync) = b.ext.get_mut::<FileSync>() else {
        return;
    };
    // Free the last reference to a large base or conflict off the core.
    defer_drop(std::mem::replace(&mut sync.base, synced.text));
    defer_drop(sync.draft_source.take());
    sync.accepted = FileStamp::new(synced.stat.as_ref(), synced.hash);
    sync.disk = synced.form;
    sync.raw_base = false;
    sync.meta_changed = b.form.meta != synced.form.meta;
    sync.reload = None;
    sync.generation += 1;
    let marks: Vec<DecorId> = sync.fading.drain(..).chain(sync.fringe.drain(..)).collect();
    let conflict = sync.conflict.take();
    let had_conflict = conflict.is_some();
    defer_drop(conflict);
    date_save(ed, buffer, synced.stat.as_ref());
    record_stat(cx, buffer, synced.stat, synced.hash);
    remove_decorations(cx.editor(), buffer, marks);
    if had_conflict {
        conflict::clear(cx, buffer);
    }
    show_note(cx.editor(), buffer);
}

pub(crate) fn sync_mut(ed: &mut Editor, buffer: BufferId) -> Option<&mut FileSync> {
    ed.buffers.get_mut(buffer)?.ext.get_mut::<FileSync>()
}

/// On load, history needs the time the file was written, which can predate the visit.
fn date_save(ed: &mut Editor, buffer: BufferId, stat: Option<&Stat>) {
    let mtime = stat.and_then(|stat| stat.mtime);
    if let (Some(b), Some(mtime)) = (ed.buffers.get_mut(buffer), mtime) {
        b.history_mut().date_save(mtime);
    }
}

/// On deletion the binding retains its last known stat for file ID comparisons.
/// The project sees each revision here, including changes that need no disk event.
fn record_stat(cx: &mut Cx<'_>, buffer: BufferId, stat: Option<Stat>, hash: Option<u128>) {
    let Some(b) = cx.editor().buffers.get_mut(buffer) else {
        return;
    };
    if let (Some(file), Some(stat)) = (b.file.as_mut(), stat.as_ref()) {
        file.stat = Some(stat.clone());
    }
    if let Some(sync) = b.ext.get_mut::<FileSync>() {
        sync.observed += 1;
        sync.unverified = None;
        sync.stat = stat;
        sync.fingerprint = hash;
        sync.seen_on_disk |= !sync.not_on_disk();
        sync.hash_prefix = None;
        let saving = sync.saving > 0;
        crate::project::config::file_seen(cx, buffer, hash, saving);
    }
}

/// The watch thread queues reports here for the editor thread.
#[derive(Debug, Default)]
struct Pending {
    buffers: Mutex<VecDeque<BufferId>>,
    /// A later report can cancel a rename while its destination is being checked.
    moves: Mutex<FxHashMap<BufferId, Arc<Rename>>>,
    ready: Notify,
}

#[derive(Debug)]
struct Rename {
    from: PathBuf,
    to: PathBuf,
}

impl Pending {
    fn push(&self, buffer: BufferId) {
        let mut buffers = self.buffers.lock();
        if !buffers.contains(&buffer) {
            buffers.push_back(buffer);
        }
        drop(buffers);
        self.ready.notify_one();
    }

    fn pop(&self) -> Option<BufferId> {
        self.buffers.lock().pop_front()
    }
}

#[derive(Debug, Default)]
struct Syncer {
    local: Option<Arc<Pending>>,
    remote: Option<Arc<Pending>>,
    /// The flag requests another check after this one.
    checking: FxHashMap<BufferId, bool>,
    replacements: FxHashMap<PathBuf, Replacements>,
}

#[derive(Debug, Default)]
struct Replacements {
    writers: usize,
    missing: FxHashSet<BufferId>,
}

fn in_checkout(dir: &Path, path: &Path, canonical: Option<&Path>) -> bool {
    ned_platform::path::below(path, dir).is_some()
        || canonical.is_some_and(|real| real != path && ned_platform::path::below(real, dir).is_some())
}

/// A checkout can unlink files before writing their replacements. Keep watching edits and
/// verify just the missing files when the last writer finishes, including on failure.
pub fn replacing_files(cx: &mut Cx<'_>, dir: &Path) -> crate::runtime::waits::EntryGuard {
    let dir = dir.to_owned();
    let active = &mut cx.editor().ext.get_or_default::<Syncer>().replacements;
    active.entry(dir.clone()).or_default().writers += 1;
    crate::runtime::waits::EntryGuard::new(cx, move |cx| {
        let active = &mut cx.editor().ext.get_or_default::<Syncer>().replacements;
        let Some(group) = active.get_mut(&dir) else { return };
        group.writers -= 1;
        if group.writers == 0
            && let Some(group) = active.remove(&dir)
        {
            // A stat started before or during checkout can still be in flight.
            for (_, b) in cx.editor().buffers.iter() {
                if let Some(file) = &b.file
                    && in_checkout(&dir, &file.path, file.canonical.as_deref())
                    && let Some(sync) = b.ext.get::<FileSync>()
                {
                    sync.replacements.set(sync.replacements.get() + 1);
                }
            }
            for buffer in group.missing {
                requeue(cx, buffer);
            }
        }
    })
}

fn queue(cx: &mut Cx<'_>, remote: bool) -> Arc<Pending> {
    let syncer = cx.editor().ext.get_or_default::<Syncer>();
    let slot = if remote {
        &mut syncer.remote
    } else {
        &mut syncer.local
    };
    if let Some(pending) = slot {
        return Arc::clone(pending);
    }
    let pending = Arc::new(Pending::default());
    *slot = Some(Arc::clone(&pending));
    let queued = Arc::clone(&pending);
    cx.spawn(
        TaskScope::Detached,
        "file sync",
        move |core| -> LocalBoxFuture<'static, ()> { Box::pin(drive(core, queued)) },
    );
    pending
}

pub fn requeue(cx: &mut Cx<'_>, buffer: BufferId) {
    // A stale poll can wait for the next tick. The ordinary queue can open a host.
    if ssh::polling() {
        return;
    }
    let remote = super::visit::bound_path(cx.editor(), buffer).is_some_and(ned_platform::fs::ssh::is_remote);
    queue(cx, remote).push(buffer);
}

#[derive(Default)]
struct HostPolls {
    shown: FxHashSet<BufferId>,
    /// Only the first batch after showing this name may reopen its host.
    newly_shown: FxHashMap<BufferId, RemoteName>,
    active: FxHashSet<ConnectionKey>,
    timer: Option<TimerId>,
}

/// Redisplay knows which windows actually reached the screen, including after unminimizing.
pub(crate) fn poll_windows(ed: &mut Editor, views: impl Iterator<Item = ViewId>, now: Instant) {
    let Some(polls) = ed.ext.get::<HostPolls>() else {
        return;
    };
    let shown = views
        .filter_map(|view| ed.views.get(view).map(|v| v.buffer))
        .filter(|&id| watched_host(ed, id).is_some())
        .collect::<FxHashSet<_>>();
    if shown == polls.shown
        && (polls.timer.is_some() || !shown.iter().any(|&id| polled_name(ed, id).is_some()))
    {
        return;
    }
    let added: Vec<_> = shown
        .difference(&polls.shown)
        .filter_map(|&id| Some((id, watched_host(ed, id)?.clone())))
        .collect();
    let polls = ed.ext.get_or_default::<HostPolls>();
    polls.newly_shown.retain(|id, _| shown.contains(id));
    polls.newly_shown.extend(added);
    polls.shown = shown;
    if let Some(timer) = polls.timer.take() {
        ed.timers.cancel(timer);
    }
    if !polls.shown.is_empty() {
        polls.timer = Some(ed.timers.add_redraw(now, Callback::Rust(Rc::new(poll_hosts))));
    }
}

fn poll_hosts(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let next = cx.services().clock.now() + REMOTE_POLL;
    let ed = cx.editor();
    let files = polled_files(ed);
    let polls = ed.ext.get_or_default::<HostPolls>();
    if files.is_empty() {
        // A new probe can rearm the timer without another transition to visible.
        polls.timer = None;
        return Ok(Value::Nil);
    }
    polls.timer = Some(ed.timers.add_redraw(next, Callback::Rust(Rc::new(poll_hosts))));
    for (host, files) in ready_hosts(files, &mut polls.active) {
        cx.spawn(TaskScope::Detached, "file sync: host", move |core| {
            Box::pin(async move {
                poll_host(&core, files).await;
                let _ = core.update(|cx| cx.editor().ext.get_or_default::<HostPolls>().active.remove(&host));
            })
        });
    }
    Ok(Value::Nil)
}

struct Polled {
    name: RemoteName,
    buffer: BufferId,
    seen: Option<Stat>,
    /// Matching metadata cannot verify an unresolved name or a link on a host without file IDs.
    resolve: bool,
}

/// A stalled connection keeps its own batch while idle connections may start another poll.
fn ready_hosts(
    files: Vec<Polled>,
    active: &mut FxHashSet<ConnectionKey>,
) -> FxHashMap<ConnectionKey, Vec<Polled>> {
    let mut groups = FxHashMap::<_, Vec<_>>::default();
    for file in files {
        groups.entry(file.name.key()).or_default().push(file);
    }
    groups.retain(|host, _| active.insert(host.clone()));
    groups
}

fn watched_host(ed: &Editor, id: BufferId) -> Option<&RemoteName> {
    let watch = state(ed, id)?.watch.as_ref()?;
    watch
        .poll
        .as_ref()
        .filter(|_| super::visit::bound_path(ed, id) == Some(watch.path.as_path()))
}

fn polled_name(ed: &Editor, id: BufferId) -> Option<&RemoteName> {
    let name = watched_host(ed, id)?;
    super::remote::hosts(ed)?.probe(name)?;
    Some(name)
}

fn polled_files(ed: &Editor) -> Vec<Polled> {
    let Some(polls) = ed.ext.get::<HostPolls>() else {
        return Vec::new();
    };
    polls
        .shown
        .iter()
        .filter_map(|&id| {
            let b = ed.buffers.get(id)?;
            let sync = b.ext.get::<FileSync>()?;
            let watch = sync.watch.as_ref()?;
            let name = watched_host(ed, id)?;
            let returning = polls.newly_shown.get(&id) == Some(name);
            if !returning {
                super::remote::hosts(ed)?.probe(name)?;
            }
            let resolve = match b.file.as_ref().and_then(|f| f.canonical.as_ref()) {
                Some(real) => real != &watch.path && sync.stat.as_ref().is_some_and(|s| s.id.is_none()),
                None => true,
            };
            Some(Polled {
                name: name.clone(),
                buffer: id,
                seen: sync.stat.clone(),
                resolve: resolve || (returning && sync.unverified.is_some()),
            })
        })
        .collect()
}

fn still_shown(ed: &Editor, file: &Polled) -> bool {
    watched_host(ed, file.buffer) == Some(&file.name)
        && ed
            .ext
            .get::<HostPolls>()
            .is_some_and(|p| p.shown.contains(&file.buffer))
}

/// A busy host may have delayed this batch. Consume each return only when its batch starts.
fn begin_poll(ed: &mut Editor, files: &mut Vec<Polled>) -> bool {
    files.retain(|file| still_shown(ed, file));
    let polls = ed.ext.get_or_default::<HostPolls>();
    let mut reopen = false;
    for file in files {
        reopen |= polls.newly_shown.remove(&file.buffer).as_ref() == Some(&file.name);
    }
    reopen
}

fn monitoring_stopped(ed: &mut Editor, files: &[Polled]) {
    if let Some(file) = files.iter().find(|file| still_shown(ed, file))
        && polled_name(ed, file.buffer).is_none()
    {
        let host = file.name.last_hop().label();
        ed.message_literal(format!(
            "Cannot reconnect to {host}. File monitoring has stopped."
        ));
    }
}

/// A failed batch says nothing about deletions. Recheck changed names only while still shown.
async fn poll_host(core: &AsyncCx, mut files: Vec<Polled>) {
    let Ok(Some((conn, reopen))) = core.update(|cx| {
        let ed = cx.editor();
        let reopen = begin_poll(ed, &mut files);
        Some((super::remote::hosts(ed)?.connection(&files.first()?.name), reopen))
    }) else {
        return;
    };
    let paths = |home: &Path| files.iter().map(|file| file.name.host_path(home)).collect();
    let lookup = conn.stat_paths(paths);
    let result = if reopen {
        lookup.await
    } else {
        ssh::poll_files(lookup).await
    };
    if let Ok((_, stats)) = result {
        for (file, stat) in files.iter().zip(stats) {
            let changed = match (stat, &file.seen) {
                (Ok(stat), Some(seen)) => file.resolve || &stat != seen || !settled(&stat),
                (Ok(_), None) => true,
                (Err(err), seen) => seen.is_some() && err.kind() == io::ErrorKind::NotFound,
            };
            if changed && core.read(|r| still_shown(r.editor(), file)).unwrap_or(false) {
                // Only the initial stat may start the host. Follow-up reads borrow its live relay.
                let _ = ssh::poll_files(check(core, file.buffer)).await;
            }
        }
    }
    if reopen && conn.probe().is_none() {
        // Keep this message behind any queued connection progress from the same attempt.
        core.services().core.apply("file sync: disconnected", move |cx| {
            monitoring_stopped(cx.editor(), &files)
        });
    }
}

#[derive(Debug)]
struct Watched {
    path: PathBuf,
    poll: Option<RemoteName>,
    target: Option<PathBuf>,
    /// The name itself changed (a link replaced or pointed elsewhere): the next check resolves it.
    relinked: Arc<AtomicBool>,
    /// Dropping a subscription stops its watch. Remote files use no local subscriptions.
    subs: Vec<WatchSub>,
}

impl Watched {
    fn resolves(&self) -> bool {
        self.relinked.swap(false, Ordering::Relaxed) || self.target.is_some()
    }
}

fn watch(cx: &mut Cx<'_>, buffer: BufferId, path: &Path, target: Option<&Path>) -> Option<Watched> {
    let relinked = Arc::new(AtomicBool::new(false));
    if ned_platform::fs::ssh::is_remote(path) {
        let poll = RemoteName::operand(path).ok().filter(|name| {
            super::remote::hosts(cx.editor()).is_some_and(|hosts| hosts.connection(name).opens_unasked())
        });
        if poll.is_some() {
            cx.editor().ext.get_or_default::<HostPolls>();
        }
        return Some(Watched {
            poll,
            path: path.to_path_buf(),
            target: None,
            relinked,
            subs: Vec::new(),
        });
    }
    let target = target.filter(|target| *target != path);
    let unresolved = cx
        .editor()
        .buffers
        .get(buffer)
        .and_then(|b| b.file.as_ref())
        .is_some_and(|file| file.canonical.is_none());
    let mut subs = vec![watch_name(cx, buffer, path, &relinked)?];
    if unresolved && target.is_none() {
        resolve_link(cx, buffer, path);
    }
    if let Some(sub) = target.and_then(|target| watch_target(cx, buffer, target)) {
        subs.push(sub);
    }
    Some(Watched {
        poll: None,
        path: path.to_path_buf(),
        target: target.map(Path::to_path_buf),
        relinked,
        subs,
    })
}

fn watch_target(cx: &mut Cx<'_>, buffer: BufferId, target: &Path) -> Option<WatchSub> {
    let watched = target.to_path_buf();
    let reports = reports(cx, buffer);
    let pending = queue(cx, false);
    let spec = WatchSpec {
        root: target.parent()?.to_path_buf(),
        depth: Depth::Dir,
        filter: Some(file_filter(target)),
        debounce: DEBOUNCE,
        max_latency: MAX_LATENCY,
    };
    let sink = move |batch: FsBatch| {
        count_reports(&batch, &watched, &reports);
        pending.push(buffer);
    };
    Some(cx.services().watch.subscribe(spec, Arc::new(sink)))
}

fn reports(cx: &mut Cx<'_>, buffer: BufferId) -> Arc<AtomicU64> {
    sync_mut(cx.editor(), buffer)
        .map(|sync| Arc::clone(&sync.reports))
        .unwrap_or_default()
}

/// Counts named writes. A new watch's first rescan alone needs only a metadata check.
fn count_reports(batch: &FsBatch, watched: &Path, reports: &AtomicU64) {
    let new_contents = |change: &FsChange| change.path == watched && change.kind != ChangeKind::Metadata;
    if batch.changes.iter().any(new_contents) {
        reports.fetch_add(1, Ordering::Relaxed);
    }
}

fn watch_name(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    path: &Path,
    relinked: &Arc<AtomicBool>,
) -> Option<WatchSub> {
    let dir = path.parent()?.to_path_buf();
    let pending = queue(cx, false);
    let spec = WatchSpec {
        root: dir,
        depth: Depth::Dir,
        filter: Some(file_filter(path)),
        debounce: DEBOUNCE,
        max_latency: MAX_LATENCY,
    };
    let watched = path.to_path_buf();
    let reports = reports(cx, buffer);
    let relinked = Arc::clone(relinked);
    let sink = move |batch: FsBatch| {
        count_reports(&batch, &watched, &reports);
        if batch.changes.iter().any(|change| {
            change.path == watched && !matches!(change.kind, ChangeKind::Modified | ChangeKind::Metadata)
        }) {
            relinked.store(true, Ordering::Relaxed);
        }
        if let Some(to) = renamed_away(&batch, &watched) {
            let moved = Rename {
                from: watched.clone(),
                to,
            };
            pending.moves.lock().insert(buffer, Arc::new(moved));
        } else if batch.changes.iter().any(|change| change.path == watched) {
            pending.moves.lock().remove(&buffer);
        }
        pending.push(buffer);
    };
    Some(cx.services().watch.subscribe(spec, Arc::new(sink)))
}

/// Keep the canonical path if only the target disappeared. Retargeting a dangling link
/// must break the old alias even when the new target is missing too.
fn reaim(cx: &mut Cx<'_>, buffer: BufferId, path: &Path, real: Option<PathBuf>, target: Option<PathBuf>) {
    let ed = cx.editor();
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let Some(file) = b.file.as_mut().filter(|file| file.path == path) else {
        return;
    };
    let resolved = ned_platform::RUNNING_ON_MACOS && file.canonical.is_none() && real.is_some();
    if real.is_some() || file.canonical != target {
        file.set_canonical(real);
    }
    let Some(sync) = b.ext.get_mut::<FileSync>().filter(|sync| {
        sync.follows(path)
            && sync
                .watch
                .as_ref()
                .is_some_and(|w| resolved || w.target != target)
    }) else {
        return;
    };
    sync.watch = None;
    let watch = watch(cx, buffer, path, target.as_deref());
    if let Some(sync) = sync_mut(cx.editor(), buffer) {
        sync.watch = watch;
    }
}

fn resolve_link(cx: &mut Cx<'_>, buffer: BufferId, path: &Path) {
    let path = path.to_path_buf();
    cx.spawn(
        TaskScope::Detached,
        "file sync: a link",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                let vfs = Arc::clone(&core.services().vfs);
                let Some(referent) = dangling_referent(&*vfs, &path).await else {
                    return;
                };
                let real = vfs.canonicalize(&path).await.ok();
                let target = real.clone().or(Some(referent)).filter(|target| *target != path);
                let _ = core.update(|cx| reaim(cx, buffer, &path, real, target));
            })
        },
    );
}

/// Match the Linux kernel's symlink limit.
const MAX_LINKS: usize = 40;

/// Follow links even to a missing file. Stop before a local link can trigger a remote lookup.
pub async fn dangling_referent(vfs: &dyn Vfs, path: &Path) -> Option<PathBuf> {
    let mut name = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        if ned_platform::fs::ssh::is_remote(&name) {
            return None;
        }
        let entry = vfs
            .lstat_many(vec![name.clone()])
            .await
            .into_iter()
            .next()
            .flatten();
        let Some(target) = entry
            .filter(|entry| entry.stat.kind == FileKind::Symlink)
            .and_then(|entry| entry.link_target)
        else {
            return (name != path).then_some(name);
        };
        name = link_referent(vfs, &name, &target).await;
    }
    None
}

/// Resolve the parent on disk so `..` after a symlink follows the file system.
/// The final component may not exist yet.
async fn link_referent(vfs: &dyn Vfs, link: &Path, target: &Path) -> PathBuf {
    let named = link
        .parent()
        .map_or_else(|| target.to_path_buf(), |dir| dir.join(target));
    resolve_parent(vfs, named).await
}

pub(super) async fn resolve_parent(vfs: &dyn Vfs, named: PathBuf) -> PathBuf {
    if ned_platform::fs::ssh::is_remote(&named) {
        return named;
    }
    if let (Some(dir), Some(leaf)) = (named.parent(), named.file_name())
        && let Ok(dir) = vfs.canonicalize(dir).await
    {
        return dir.join(leaf);
    }
    crate::project::root::normalize(&named)
}

/// A backup rename followed by a replacement leaves the buffer at the original name.
fn renamed_away(batch: &FsBatch, watched: &Path) -> Option<PathBuf> {
    let (at, to) = batch
        .changes
        .iter()
        .enumerate()
        .rev()
        .find_map(|(at, change)| match &change.kind {
            ChangeKind::Renamed { from } if from == watched && change.path != watched => {
                Some((at, &change.path))
            }
            _ => None,
        })?;
    let back = batch.changes[at + 1..]
        .iter()
        .any(|change| change.path == watched);
    (!back).then(|| to.clone())
}

async fn drive(core: AsyncCx, pending: Arc<Pending>) {
    let slots = Arc::new(Semaphore::new(MAX_CHECKS));
    loop {
        let Some(buffer) = pending.pop() else {
            pending.ready.notified().await;
            continue;
        };
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            return;
        };
        let started = core.update(|cx| start_check(cx, buffer, slot));
        if started.is_err() {
            tracing::debug!(target: "ned_core", "file sync: the editor was busy");
        }
    }
}

/// Text buffers stay at their old name. Only pictures need the destination checked.
fn picture_move(ed: &Editor, buffer: BufferId) -> Option<Arc<Rename>> {
    let mut moves = ed.ext.get::<Syncer>()?.local.as_ref()?.moves.lock();
    let moved = moves.get(&buffer)?;
    if crate::image::display(ed, buffer).is_some() {
        Some(Arc::clone(moved))
    } else {
        moves.remove(&buffer);
        None
    }
}

/// Check the old name last. A save may have put it back after moving the file to a backup.
async fn destination(core: &AsyncCx, moved: &Rename) -> Option<Stat> {
    if ned_platform::fs::ssh::is_remote(&moved.to) {
        return None;
    }
    let vfs = &core.services().vfs;
    let stat = vfs.stat(&moved.to).await.ok()?;
    vfs.lstat(&moved.from)
        .await
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        .then_some(stat)
}

/// Only the same report may commit the move, even if a second rename used both names again.
/// The binding keeps the last stat even when a rescan has already reported the deletion.
fn follow_picture(cx: &mut Cx<'_>, buffer: BufferId, moved: &Arc<Rename>, target: Option<Stat>) {
    let ed = cx.editor();
    let Some(pending) = ed.ext.get::<Syncer>().and_then(|s| s.local.as_ref()) else {
        return;
    };
    let file = ed.buffers.get(buffer).and_then(|b| b.file.as_ref());
    let seen = file
        .filter(|f| f.path == moved.from)
        .and_then(|f| f.stat.as_ref());
    let follows = target.zip(seen).is_some_and(|(target, seen)| {
        target.id.is_some() && target.moves_as(seen) && crate::image::display(ed, buffer).is_some()
    });
    let mut moves = pending.moves.lock();
    if !moves.get(&buffer).is_some_and(|last| Arc::ptr_eq(last, moved)) {
        return;
    }
    moves.remove(&buffer);
    drop(moves);
    if follows {
        super::visit::renamed(cx, buffer, moved.to.clone());
    }
}

fn start_check(cx: &mut Cx<'_>, buffer: BufferId, slot: OwnedSemaphorePermit) {
    let syncer = cx.editor().ext.get_or_default::<Syncer>();
    if let Some(again) = syncer.checking.get_mut(&buffer) {
        *again = true;
        return;
    }
    syncer.checking.insert(buffer, false);
    let moved = picture_move(cx.editor(), buffer);
    cx.spawn(
        TaskScope::Detached,
        "file check",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                if let Some(moved) = moved {
                    let target = destination(&core, &moved).await;
                    let _ = core.update(|cx| follow_picture(cx, buffer, &moved, target));
                }
                if let Err(err) = check(&core, buffer).await {
                    tracing::debug!(target: "ned_core", "file sync: {err}");
                }
                drop(slot);
                let _ = core.update(|cx| check_ended(cx, buffer));
            })
        },
    );
}

fn check_ended(cx: &mut Cx<'_>, buffer: BufferId) {
    let syncer = cx.editor().ext.get_or_default::<Syncer>();
    if syncer.checking.remove(&buffer) == Some(true) {
        requeue(cx, buffer);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checked {
    /// Also covers deferred checks during saves or open transactions.
    Unchanged,
    Unverified,
    /// Read permission was denied despite matching metadata. The privileged writer can compare bytes.
    ReadDenied,
    Reloaded,
    Conflict,
    Deleted,
    /// Undecodable bytes can reload as a raw view.
    Undecodable,
}

struct Seen {
    path: PathBuf,
    git_text: bool,
    stat: Option<Stat>,
    fingerprint: Option<u128>,
    raw: bool,
    disk: FileForm,
    base: Text,
    raw_base: bool,
    generation: u64,
    observed: u64,
    replacements: u64,
    reports: u64,
    unread: bool,
    current: Text,
    version: Version,
    modified: bool,
    own_claims: Vec<SystemTime>,
    cancel: CancelToken,
    resolve: bool,
    canonical: Option<PathBuf>,
}

impl Seen {
    fn current_sync(&self, sync: &FileSync) -> bool {
        sync.follows(&self.path) && sync.generation == self.generation && sync.observed == self.observed
    }

    fn of(ed: &mut Editor, buffer: BufferId) -> Option<Seen> {
        ed.flush(buffer);
        let b = ed.buffers.get_mut(buffer)?;
        let loading = b.flags.contains(BufferFlags::LOADING);
        let sync = b.ext.get_mut::<FileSync>()?;
        if sync.defer_for_save() || loading {
            return None;
        }
        let (b, sync) = (ed.buffers.get(buffer)?, state(ed, buffer)?);
        let file = b.file.as_ref()?;
        let path = file.path.clone();
        let reports = sync.report_count();
        Some(Seen {
            git_text: crate::edit_session::git_text(&path)
                && crate::edit_session::session_of(ed, buffer).is_some(),
            path,
            canonical: file.canonical.clone(),
            stat: sync.stat.clone(),
            fingerprint: sync.fingerprint,
            raw: sync.is_raw(),
            disk: sync.disk,
            base: sync.base.clone(),
            raw_base: sync.raw_base,
            generation: sync.generation,
            observed: sync.observed,
            replacements: sync.replacements.get(),
            reports,
            unread: reports != sync.reports_read || sync.unverified.is_some(),
            current: b.text().clone(),
            version: b.version(),
            modified: b.modified() || sync.meta_changed || !reverts(ed, buffer),
            own_claims: sync.own_claims.iter().copied().collect(),
            cancel: sync.checks.0.child(),
            resolve: sync.watch.as_ref().is_some_and(Watched::resolves),
        })
    }
}

enum Disk {
    /// The file holds the bytes last seen (ned's own write, a touch).
    Same,
    /// The file returned to the merge base, including its encoding, BOM and line ending.
    AsBase,
    AsBuffer(Text, FileForm),
    Changed {
        text: Text,
        form: FileForm,
        raw: bool,
        undecodable: Option<String>,
    },
    /// Bytes that do not decode, too many for a raw view, and why.
    TooRaw(String),
}

struct Found {
    path: PathBuf,
    stat: Stat,
    hash: u128,
    hash_prefix: Option<usize>,
    disk: Disk,
    change: DiskChange,
    plan: Option<FileChange>,
    version: Version,
    generation: u64,
    observed: u64,
    reports: u64,
}

pub async fn check(core: &AsyncCx, buffer: BufferId) -> Result<Checked, CmdError> {
    check_file(core, buffer, false).await
}

/// Reads the bytes even with matching metadata, for a decision about the file's contents.
pub(super) async fn check_contents(core: &AsyncCx, buffer: BufferId) -> Result<Checked, CmdError> {
    check_file(core, buffer, true).await
}

async fn check_file(core: &AsyncCx, buffer: BufferId, contents: bool) -> Result<Checked, CmdError> {
    let Some(seen) = core.update(|cx| Seen::of(cx.editor(), buffer))? else {
        return Ok(Checked::Unchanged);
    };
    let cancel = seen.cancel.clone();
    // Keep the disk read and comparison out of every enclosing file visit future.
    cancellable(&cancel, Box::pin(check_seen(core, buffer, contents, seen))).await?
}

async fn check_seen(
    core: &AsyncCx,
    buffer: BufferId,
    contents: bool,
    seen: Seen,
) -> Result<Checked, CmdError> {
    let vfs = Arc::clone(&core.services().vfs);
    let stat = match vfs.stat(&seen.path).await {
        Ok(stat) if stat.kind == FileKind::File => stat,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Watch the missing link target so we see it appear.
            let referent = if seen.resolve {
                dangling_referent(&*vfs, &seen.path).await
            } else {
                None
            };
            let deleted_link = match &seen.canonical {
                Some(real) if real != &seen.path && referent.is_none() => vfs.stat(real).await.is_ok(),
                _ => false,
            };
            if referent.is_some() || deleted_link {
                core.update(|cx| {
                    if state(cx.editor(), buffer).is_some_and(|sync| seen.current_sync(sync)) {
                        reaim(cx, buffer, &seen.path, None, referent);
                    }
                })?;
            }
            return gone(core, buffer, &seen, contents);
        }
        // Never try to read a device or a pipe. Even a failed check supersedes older reads.
        other => {
            core.update(|cx| {
                if let Some(sync) = sync_mut(cx.editor(), buffer)
                    && seen.current_sync(sync)
                {
                    sync.observed += 1;
                    sync.unverified = other.ok().or_else(|| sync.stat.clone());
                }
            })?;
            return Ok(Checked::Unverified);
        }
    };
    // A host has no link watch. Verify a cached alias before reusing it and retry a failed lookup
    // even when the file's metadata has settled.
    let remote = ned_platform::fs::ssh::is_remote(&seen.path);
    let same_stat = seen.stat.as_ref() == Some(&stat);
    let mut unchanged = !contents && same_stat && settled(&stat) && !seen.unread;
    if seen.resolve || seen.canonical.as_ref() != Some(&seen.path) || (remote && !same_stat) {
        let real = vfs.canonicalize(&seen.path).await.ok();
        // Two targets can have the same size and time on a host without file IDs.
        unchanged &= real == seen.canonical;
        let target = real.clone().filter(|p| !remote && *p != seen.path);
        core.update(|cx| {
            if state(cx.editor(), buffer).is_some_and(|sync| seen.current_sync(sync)) {
                reaim(cx, buffer, &seen.path, real, target);
            }
        })?;
    }
    if unchanged {
        core.update(|cx| {
            if let Some(sync) = sync_mut(cx.editor(), buffer)
                && seen.current_sync(sync)
            {
                sync.observed += 1;
            }
        })?;
        return Ok(Checked::Unchanged);
    }
    let (bytes, prefix) = match read_text(&*vfs, &seen.path, seen.git_text).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return gone(core, buffer, &seen, contents),
        Err(err) => {
            core.update(|cx| {
                let ed = cx.editor();
                if let Some(sync) = sync_mut(ed, buffer)
                    && seen.current_sync(sync)
                {
                    sync.observed += 1;
                    let changed =
                        sync.stat.as_ref() != Some(&stat) && sync.unverified.as_ref() != Some(&stat);
                    sync.unverified = Some(stat);
                    if changed {
                        ed.message(format!(
                            "Cannot verify the change to {}: {err}",
                            shown(&seen.path)
                        ));
                    }
                }
            })?;
            return Ok(if same_stat && ned_platform::fs::privileged::is_refusal(&err) {
                Checked::ReadDenied
            } else {
                Checked::Unverified
            });
        }
    };
    let by = core.read(|r| attributed(r.editor(), buffer, &seen.path, stat.mtime, &seen.own_claims))?;
    let cancel = seen.cancel.clone();
    let found = core
        .services()
        .cpu
        .run(Prio::Background, cancel, move |cancel| {
            examine(seen, stat, (&bytes, prefix), by, cancel)
        })
        .await??;
    Ok(core.update(|cx| settle(cx, buffer, found))?)
}

/// Two writes in the same timestamp tick can have identical metadata.
fn settled(stat: &Stat) -> bool {
    stat.mtime
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .is_some_and(|age| age > RACY)
}

/// Own saves already match the last fingerprint, so they cannot explain a change.
fn attributed(
    ed: &Editor,
    buffer: BufferId,
    path: &Path,
    mtime: Option<SystemTime>,
    own: &[SystemTime],
) -> (Attribution, SystemTime) {
    let at = mtime.unwrap_or_else(SystemTime::now);
    let canonical = ed
        .buffers
        .get(buffer)
        .and_then(|b| b.file.as_ref()?.canonical.as_deref());
    let by = match attribution::resolve_skipping(ed, path, at, own) {
        Attribution::External => canonical.map_or(Attribution::External, |real| {
            attribution::resolve_skipping(ed, real, at, own)
        }),
        claimed => claimed,
    };
    (by, at)
}

fn examine(
    seen: Seen,
    stat: Stat,
    (bytes, hash_prefix): (&[u8], Option<usize>),
    (by, at): (Attribution, SystemTime),
    cancel: &CancelToken,
) -> Result<Found, Cancelled> {
    let hash = xxh3_128(bytes);
    let change = DiskChange {
        by,
        at,
        clock: ned_platform::time::local_time_of_day(at),
    };
    let mut plan = None;
    let disk = if seen.fingerprint == Some(hash) {
        Disk::Same
    } else {
        match decoded(&seen, bytes) {
            Err(why) => Disk::TooRaw(why),
            Ok((text, form, None)) if !seen.raw_base && text == seen.base && form.meta == seen.disk.meta => {
                Disk::AsBase
            }
            Ok((text, form, None)) if text == seen.current => Disk::AsBuffer(text, form),
            Ok((text, form, undecodable)) => {
                if !seen.modified {
                    plan = Some(FileChange::reload(&seen.current, &text, seen.version, cancel)?);
                }
                Disk::Changed {
                    raw: seen.raw || undecodable.is_some(),
                    text,
                    form,
                    undecodable,
                }
            }
        }
    };
    Ok(Found {
        path: seen.path,
        stat,
        hash,
        hash_prefix,
        disk,
        change,
        plan,
        version: seen.version,
        generation: seen.generation,
        observed: seen.observed,
        reports: seen.reports,
    })
}

fn decoded(seen: &Seen, bytes: &[u8]) -> Result<(Text, FileForm, Option<String>), String> {
    if seen.raw {
        if !raw_fits(bytes.len()) {
            return Err("too large to show raw".to_owned());
        }
        return Ok((raw_view(bytes), seen.disk, None));
    }
    let decoded = if seen.git_text {
        decode_git_text(bytes)
    } else {
        decode_again(bytes, seen.disk)
    };
    match decoded {
        Ok((text, _)) if check_size(text.len()).is_err() => Err("too large".to_owned()),
        Ok((text, meta)) => {
            let form = seen.disk.reread(&text, meta);
            Ok((text, form, None))
        }
        Err(err) if raw_fits(bytes.len()) => {
            Ok((raw_view(bytes), FileForm::default(), Some(err.to_string())))
        }
        Err(err) => Err(err.to_string()),
    }
}

struct Now {
    modified: bool,
    current: bool,
}

/// Typing during the check invalidates a reload plan but needn't delay a conflict warning.
fn settle(cx: &mut Cx<'_>, buffer: BufferId, found: Found) -> Checked {
    let Some(now) = settle_state(cx, buffer, &found) else {
        // A decision can rely on a later check only if it verified the very same file.
        let verified = state(cx.editor(), buffer)
            .is_some_and(|s| s.follows(&found.path) && s.verified(Some(&found.stat), Some(found.hash)));
        defer_drop(found);
        return if verified {
            Checked::Unchanged
        } else {
            Checked::Unverified
        };
    };
    let Found {
        stat,
        hash,
        hash_prefix,
        disk,
        change,
        plan,
        reports,
        ..
    } = found;
    let ed = cx.editor();
    let checked = match (disk, plan) {
        (Disk::Same, plan) => {
            defer_drop(plan);
            record_stat(cx, buffer, Some(stat), Some(hash));
            Checked::Unchanged
        }
        (Disk::AsBase, plan) => {
            defer_drop(plan);
            record_stat(cx, buffer, Some(stat), Some(hash));
            take_conflict(cx, buffer);
            Checked::Unchanged
        }
        (Disk::TooRaw(why), plan) => {
            defer_drop(plan);
            let name = file_name(ed, buffer);
            if let Some(sync) = sync_mut(ed, buffer) {
                sync.observed += 1;
                sync.unverified = Some(stat);
            }
            ed.message_literal(format!(
                "{name} changed on disk and is {why}; the buffer keeps its text"
            ));
            return Checked::Unverified;
        }
        (Disk::AsBuffer(text, form), plan) if now.current => {
            defer_drop(plan);
            let synced = Synced {
                text,
                form,
                stat: Some(stat),
                hash: Some(hash),
            };
            adopt(cx, buffer, synced);
            Checked::Unchanged
        }
        (Disk::Changed { text, form, raw, .. }, plan) if now.modified => {
            defer_drop(plan);
            let theirs = Conflict {
                theirs: text,
                form,
                change,
                raw,
            };
            disagree(cx, buffer, theirs, (stat, hash));
            Checked::Conflict
        }
        (
            Disk::Changed {
                text,
                form,
                raw,
                undecodable,
            },
            Some(plan),
        ) if now.current => {
            let synced = Synced {
                text,
                form,
                stat: Some(stat),
                hash: Some(hash),
            };
            reload(cx, buffer, plan, synced, change, (raw, undecodable))
        }
        stale => {
            defer_drop(stale);
            requeue(cx, buffer);
            return Checked::Unchanged;
        }
    };
    if let Some(sync) = sync_mut(cx.editor(), buffer) {
        sync.reports_read = reports;
        sync.hash_prefix = hash_prefix;
    }
    checked
}

fn settle_state(cx: &mut Cx<'_>, buffer: BufferId, found: &Found) -> Option<Now> {
    let ed = cx.editor();
    let b = ed.buffers.get(buffer)?;
    let (busy, version) = (b.open_tx().is_some(), b.version());
    let modified = b.modified() || !reverts(ed, buffer);
    let sync = sync_mut(ed, buffer)?;
    if sync.defer_for_save() {
        return None;
    }
    if !sync.follows(&found.path)
        || sync.generation != found.generation
        || sync.observed != found.observed
        // Stale matching bytes would mark a draft saved, letting the next report reload over it.
        || sync.report_count() != found.reports
        || busy
    {
        requeue(cx, buffer);
        return None;
    }
    Some(Now {
        modified: modified || sync.meta_changed,
        current: version == found.version,
    })
}

fn reverts(ed: &Editor, buffer: BufferId) -> bool {
    opt(ed, AUTO_REVERT, buffer, ViewId::default())
}

fn file_name(ed: &Editor, buffer: BufferId) -> Arc<str> {
    shown(
        &ed.buffers
            .get(buffer)
            .and_then(|b| b.file.as_ref())
            .map(|f| f.path.clone())
            .unwrap_or_default(),
    )
}

/// Matching text settles the conflict, but pending format choices must survive.
fn adopt(cx: &mut Cx<'_>, buffer: BufferId, mut synced: Synced) {
    if let Some(b) = cx.editor().buffers.get_mut(buffer) {
        let version = b.version();
        b.mark_saved(version);
        defer_drop(std::mem::replace(&mut synced.text, b.text().clone()));
        if let Some(sync) = b.ext.get::<FileSync>() {
            b.form = b.form.merged(sync.disk, synced.form);
        }
    }
    resynced(cx, buffer, synced);
    super::revert::notify(cx.editor(), buffer, true);
}

fn take_conflict(cx: &mut Cx<'_>, buffer: BufferId) {
    let Some(conflict) = sync_mut(cx.editor(), buffer).and_then(|sync| sync.conflict.take()) else {
        return;
    };
    defer_drop(conflict);
    conflict::clear(cx, buffer);
}

fn reload(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    plan: FileChange,
    mut synced: Synced,
    change: DiskChange,
    (raw, undecodable): (bool, Option<String>),
) -> Checked {
    let applied = plan.prepared.changes.clone();
    let Some(before) = cx.editor().buffers.get(buffer).map(|b| b.text().clone()) else {
        defer_drop((synced.text, applied));
        return Checked::Unchanged;
    };
    if let Err(err) = apply(cx, buffer, plan, Origin::Disk) {
        defer_drop((synced.text, applied, before));
        if err == EditError::Stale {
            requeue(cx, buffer);
            return Checked::Unchanged;
        }
        return Checked::Unverified;
    }
    let ed = cx.editor();
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return Checked::Unchanged;
    };
    // Use the buffer's rope to share unchanged text with the previous version.
    defer_drop(std::mem::replace(&mut synced.text, b.text().clone()));
    let path = b.file.as_ref().map(|f| f.path.clone()).unwrap_or_default();
    b.form = synced.form;
    if raw {
        b.flags.insert(BufferFlags::READ_ONLY);
        let version = b.version();
        if let Some(sync) = b.ext.get_mut::<FileSync>() {
            sync.raw = Some(version);
        }
    }
    resynced(cx, buffer, synced);
    let Some(sync) = sync_mut(cx.editor(), buffer) else {
        return Checked::Unchanged;
    };
    sync.reload = Some(change);
    let generation = sync.generation;
    show_note(cx.editor(), buffer);
    mark_changes(cx, buffer, &before, &applied, generation);
    defer_drop((applied, before));
    let ed = cx.editor();
    changed_on_disk(ed, buffer, &path, &change, Outcome::Reloaded);
    super::revert::notify(ed, buffer, true);
    match undecodable {
        Some(why) => {
            let key = crate::keymap::describe::KeyNames::new(ed, buffer).key("file.set_encoding");
            ed.message_literal(format!(
                "{} changed on disk and is {why}: it shows raw and read-only; {key} reopens it in its encoding", shown(&path)
            ));
            Checked::Undecodable
        }
        None => Checked::Reloaded,
    }
}

/// Replace the raw view in undo history so undo cannot restore escapes as editable file text.
pub(crate) fn apply(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    plan: FileChange,
    origin: Origin,
) -> Result<(), EditError> {
    let ed = cx.editor();
    let mut caps = Caps::WRITABLE;
    if origin == Origin::Disk
        && let Some(raw) = state(ed, buffer).and_then(|sync| sync.raw)
    {
        // Edits or undo in a raw view leave escapes in older nodes or branches.
        caps |= if raw == plan.prepared.base {
            Caps::AMEND
        } else {
            Caps::NO_UNDO
        };
    }
    if ed
        .buffers
        .get(buffer)
        .is_none_or(|b| b.open_tx().is_some() || b.version() != plan.prepared.base)
    {
        defer_drop(plan);
        return Err(EditError::Stale);
    }
    let applied = match cx.edit_with(buffer, origin, caps) {
        Ok(mut tx) => plan.apply(&mut tx),
        Err(err) => {
            defer_drop(plan);
            return Err(err);
        }
    };
    let version = commit_buffer(cx, buffer);
    applied?;
    if origin == Origin::Disk {
        let ed = cx.editor();
        if let Some(b) = ed.buffers.get_mut(buffer) {
            let at = version.unwrap_or_else(|| b.version());
            b.mark_saved(at);
        }
    }
    Ok(())
}

fn disagree(cx: &mut Cx<'_>, buffer: BufferId, theirs: Conflict, (stat, hash): (Stat, u128)) {
    let ed = cx.editor();
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let path = b.file.as_ref().map(|f| f.path.clone()).unwrap_or_default();
    let change = theirs.change;
    let Some(sync) = b.ext.get_mut::<FileSync>() else {
        return;
    };
    let previous = sync.conflict.replace(theirs);
    let announce = previous.is_none();
    defer_drop(previous);
    record_stat(cx, buffer, Some(stat), Some(hash));
    conflict::show(cx, buffer);
    let ed = cx.editor();
    if announce {
        let hint = crate::keymap::describe::substitute_keys(
            ed,
            buffer,
            r"\[file.conflict_take_disk] takes it, \[file.conflict_keep_buffer] keeps yours, \[file.conflict_merge] merges",
        );
        ed.message_literal(format!(
            "{} changed on disk ({}); {hint}",
            shown(&path),
            change.describe()
        ));
    }
    changed_on_disk(ed, buffer, &path, &change, Outcome::Conflict);
}

/// Clearing the stat and fingerprint suppresses repeat notices and lets the next save recreate the file.
fn deleted(cx: &mut Cx<'_>, buffer: BufferId, change: DiskChange) {
    record_stat(cx, buffer, None, None);
    take_conflict(cx, buffer);
    let Some(b) = cx.editor().buffers.get(buffer) else {
        return;
    };
    let name = Arc::clone(b.name());
    let path = b.file.as_ref().map(|f| f.path.clone()).unwrap_or_default();
    notify(cx, Notification::info(&format!("{name} was deleted on disk")));
    changed_on_disk(cx.editor(), buffer, &path, &change, Outcome::Deleted);
}

/// A missing file may be new or already reported deleted.
fn gone(core: &AsyncCx, buffer: BufferId, seen: &Seen, contents: bool) -> Result<Checked, CmdError> {
    let (by, at) = core.read(|r| attributed(r.editor(), buffer, &seen.path, None, &seen.own_claims))?;
    let change = DiskChange { by, at, clock: None };
    // A watcher can wait. A decision about the bytes must not use a cached conflict.
    let deferred = if contents {
        Checked::Unverified
    } else {
        Checked::Unchanged
    };
    Ok(core.update(|cx| {
        if directory_move(cx.editor(), buffer).is_some() {
            return deferred;
        }
        if let Some(syncer) = cx.editor().ext.get_mut::<Syncer>()
            && let Some((_, group)) = syncer
                .replacements
                .iter_mut()
                .find(|(dir, _)| in_checkout(dir, &seen.path, seen.canonical.as_deref()))
        {
            // Polls may only borrow a live host while the buffer is visible.
            if !ssh::polling() {
                group.missing.insert(buffer);
            }
            return deferred;
        }
        let Some(sync) = sync_mut(cx.editor(), buffer) else {
            return deferred;
        };
        if sync.defer_for_save() || sync.moving != 0 {
            return deferred;
        }
        // A later watch event may already describe the replacement file.
        if !seen.current_sync(sync)
            || seen.replacements != sync.replacements.get()
            || seen.reports != sync.report_count()
        {
            requeue(cx, buffer);
            return deferred;
        }
        if sync.not_on_disk() {
            sync.unverified = None;
            sync.observed += 1;
            sync.reports_read = seen.reports;
            return Checked::Unchanged;
        }
        deleted(cx, buffer, change);
        Checked::Deleted
    })?)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Reloaded,
    Conflict,
    Deleted,
}

fn changed_on_disk(ed: &mut Editor, buffer: BufferId, path: &Path, change: &DiskChange, outcome: Outcome) {
    let field = |name: &str, value: Value| (Arc::from(name), value);
    let data = BTreeMap::from([
        field("buffer", Value::Handle(Handle::Buffer(buffer))),
        field(
            "path",
            Value::Str(Arc::from(ned_platform::path::shown(path).as_ref())),
        ),
        field("by", Value::Str(Arc::from(change.by.label()))),
        field("reloaded", Value::Bool(outcome == Outcome::Reloaded)),
        field("deleted", Value::Bool(outcome == Outcome::Deleted)),
    ]);
    ed.queue_event(
        EventKind::Feature(Arc::from(CHANGED_ON_DISK)),
        Some(buffer),
        vec![Value::Map(Rc::new(data))],
    );
}

/// Only the endpoints need ranges, but an interior edit may be the only surviving text.
fn marked_ranges(before: &Text, after: &Text, applied: &ChangeSet) -> Vec<(std::ops::Range<usize>, bool)> {
    let n = applied.edits().len();
    let per = n.div_ceil(MAX_MARKED).max(1);
    if per == 1 {
        return (0..n).map(|i| edit_mark(before, after, applied, i)).collect();
    }
    (0..n)
        .step_by(per)
        .map(|first| {
            let last = (first + per).min(n) - 1;
            let start = edit_mark(before, after, applied, first).0.start;
            let end = edit_mark(before, after, applied, last).0.end;
            let holds = (first..=last).any(|i| holds_text(before, applied, i));
            (start..end, holds)
        })
        .collect()
}

fn holds_text(before: &Text, applied: &ChangeSet, i: usize) -> bool {
    if !applied.post_range(i).is_empty() {
        return true;
    }
    let at = &applied.edits()[i].at;
    let starts_line = |p: usize| p == 0 || before.rope().byte(p - 1) == b'\n';
    !(starts_line(at.start) && (at.end == before.len() || starts_line(at.end)))
}

/// Whole-line deletions get only a fringe mark. Partial deletions highlight the remaining line.
fn edit_mark(before: &Text, after: &Text, applied: &ChangeSet, i: usize) -> (std::ops::Range<usize>, bool) {
    let post = applied.post_range(i);
    if !post.is_empty() {
        return (post, true);
    }
    if !holds_text(before, applied, i) {
        return (post, false);
    }
    let line = after.line_of(post.start);
    (
        after.line_range(line).start..after.line_range(line + 1).start,
        true,
    )
}

fn mark_changes(cx: &mut Cx<'_>, buffer: BufferId, before: &Text, applied: &ChangeSet, generation: u64) {
    let ed = cx.editor();
    let highlights = opt(ed, RELOAD_HIGHLIGHT, buffer, ViewId::default());
    let ns = crate::decor::namespace(ed, NAMESPACE);
    let (Some(highlight), Some(fringe)) = (ed.reg.faces.id(RELOADED_FACE), ed.reg.faces.id(FRINGE_FACE))
    else {
        return;
    };
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let ranges = marked_ranges(before, b.text(), applied);
    let mut fading = Vec::new();
    let mut marks = Vec::new();
    let decor = &mut b.derived().decor;
    for (range, holds_text) in ranges {
        let kind = if holds_text {
            if highlights {
                fading.push(decor.add(ns, line_face(range.clone(), highlight)));
            }
            VcsKind::Changed
        } else {
            VcsKind::Deleted
        };
        marks.push(decor.add(ns, fringe_mark(range.start, kind, fringe)));
    }
    if let Some(sync) = b.ext.get_mut::<FileSync>() {
        sync.fading = fading;
        sync.fringe = marks;
    }
    if !highlights {
        return;
    }
    let start = cx.services().clock.now();
    cx.spawn(
        TaskScope::Detached,
        "file reload fade",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                for step in 1..=FADE_STEPS {
                    core.sleep_until(start + FADE * step as u32 / FADE_STEPS as u32)
                        .await;
                    if core.update(|cx| fade(cx.editor(), buffer, generation, step)).ok() != Some(true) {
                        return;
                    }
                }
            })
        },
    );
}

fn line_face(range: std::ops::Range<usize>, face: FaceId) -> Decoration {
    Decoration {
        range,
        kind: DecorKind::LineFace { face },
        priority: 10,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: true,
        data: None,
    }
}

fn fringe_mark(at: usize, kind: VcsKind, face: FaceId) -> Decoration {
    Decoration {
        range: at..at,
        kind: DecorKind::Fringe {
            side: FringeSide::Left,
            item: FringeItem {
                bitmap: FringeBitmap::Vcs(kind),
                face,
                priority: 10,
            },
        },
        priority: 10,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn fade(ed: &mut Editor, buffer: BufferId, generation: u64, step: usize) -> bool {
    let ns = crate::decor::namespace(ed, NAMESPACE);
    let face = FADING_FACES.get(step - 1).and_then(|name| ed.reg.faces.id(name));
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return false;
    };
    let Some(sync) = b.ext.get_mut::<FileSync>() else {
        return false;
    };
    if sync.generation != generation {
        return false;
    }
    let old = std::mem::take(&mut sync.fading);
    let decor = &mut b.derived().decor;
    let mut next = Vec::new();
    for id in old {
        let range = decor.get(id).map(|(range, ..)| range);
        decor.remove(ns, id);
        if let (Some(range), Some(face)) = (range, face) {
            next.push(decor.add(ns, line_face(range, face)));
        }
    }
    let going_on = face.is_some();
    if let Some(sync) = b.ext.get_mut::<FileSync>() {
        sync.fading = next;
    }
    going_on
}

pub(crate) fn remove_decorations(ed: &mut Editor, buffer: BufferId, ids: impl IntoIterator<Item = DecorId>) {
    let ns = crate::decor::namespace(ed, NAMESPACE);
    ed.flush(buffer);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        let decor = &mut b.derived().decor;
        for id in ids {
            decor.remove(ns, id);
        }
    }
}

/// Keeps the latest disk state available underneath a running command, including during full blame.
pub(crate) struct FileNote(pub ModeLineProcess);

pub(crate) fn show_note(ed: &mut Editor, buffer: BufferId) {
    let note = note(ed, buffer);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        if let Some(note) = note {
            b.ext.insert(FileNote(ModeLineProcess {
                spans: vec![note],
                running: false,
            }));
        } else {
            b.ext.remove::<FileNote>();
        }
    }
}

fn note(ed: &Editor, buffer: BufferId) -> Option<Span> {
    let face = ed.reg.faces.id(conflict::BANNER_FACE);
    let (text, face) = state(ed, buffer).and_then(|sync| match (&sync.conflict, sync.reload) {
        (Some(_), _) => Some((String::from(" ⚠ changed on disk"), face)),
        (None, Some(change)) => Some((format!(" ↻ {}", change.describe()), None)),
        (None, None) => None,
    })?;
    Some(Span::new(text, &face.into_iter().collect::<Vec<_>>()))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let bg = |a: u8| FaceSpec {
        bg: Some(ColorRef::Rgba(Rgba { a, ..HIGHLIGHT })),
        extend: Some(true),
        ..FaceSpec::default()
    };
    install_options(reg)?;
    reg.face(RELOADED_FACE, bg(fade_alpha(0)));
    for (step, name) in FADING_FACES.into_iter().enumerate() {
        reg.face(name, bg(fade_alpha(step + 1)));
    }
    reg.face(
        FRINGE_FACE,
        FaceSpec {
            fg: Some(ColorRef::Rgba(FRINGE)),
            ..FaceSpec::default()
        },
    );
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread creates and inspects its private file fixtures"
)]
mod tests {
    use super::*;
    use futures_util::future::BoxFuture;
    use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile};

    const HOST_LINK: &str = "host-link";
    const HOST_TARGET: &str = "/ssh:nohost:/dir/file";

    struct Asked {
        inner: Arc<dyn Vfs>,
        names: Mutex<Vec<PathBuf>>,
    }

    impl Asked {
        fn local(&self, p: &Path) -> io::Result<()> {
            self.names.lock().push(p.to_path_buf());
            if ned_platform::fs::ssh::is_remote(p) {
                return Err(io::Error::other("a host was asked"));
            }
            Ok(())
        }
    }

    impl Vfs for Asked {
        fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            match self.local(p) {
                Ok(()) => self.inner.read(p),
                Err(err) => Box::pin(async move { Err(err) }),
            }
        }

        fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            match self.local(p) {
                Ok(()) => self.inner.stat(p),
                Err(err) => Box::pin(async move { Err(err) }),
            }
        }

        fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
            if paths.iter().any(|p| self.local(p).is_err()) {
                let n = paths.len();
                return Box::pin(async move { vec![None; n] });
            }
            // A Windows drive would turn the target into an invalid local name, C:/ssh:nohost:/...
            if ned_platform::RUNNING_ON_WINDOWS && paths == [Path::new(HOST_LINK)] {
                let link = DirEntry {
                    name: HOST_LINK.into(),
                    stat: Stat {
                        kind: FileKind::Symlink,
                        ..Stat::default()
                    },
                    link_target: Some(HOST_TARGET.into()),
                };
                return Box::pin(async move { vec![Some(link)] });
            }
            self.inner.lstat_many(paths)
        }

        fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
            match self.local(p) {
                Ok(()) => self.inner.canonicalize(p),
                Err(err) => Box::pin(async move { Err(err) }),
            }
        }

        fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            match self.local(p) {
                Ok(()) => self.inner.list_dir(p),
                Err(err) => Box::pin(async move { Err(err) }),
            }
        }

        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            match self.local(p) {
                Ok(()) => self.inner.save(p, data, request),
                Err(err) => Box::pin(async move { Err(err) }),
            }
        }
    }

    #[test]
    fn a_local_link_written_as_a_host_s_file_asks_no_host() {
        crate::files::visit::tests::with_file("sync-host-link", async |t, _, path, _| {
            let link = if ned_platform::RUNNING_ON_WINDOWS {
                PathBuf::from(HOST_LINK)
            } else {
                let link = path.with_file_name(HOST_LINK);
                if !ned_platform::test_tools::symlink_or_skip(HOST_TARGET, &link) {
                    return;
                }
                link
            };
            let vfs = Asked {
                inner: Arc::clone(&t.core.services().vfs),
                names: Mutex::default(),
            };
            assert_eq!(dangling_referent(&vfs, &link).await, None);
            let names = vfs.names.lock();
            assert!(names.contains(&link), "{names:?}");
            assert!(
                !names.iter().any(|p| ned_platform::fs::ssh::is_remote(p)),
                "{names:?}"
            );
        });
    }

    #[test]
    fn context_and_watch_snapshots_map_pending_edits() {
        crate::files::visit::tests::with_file("sync-edits", async |t, b, _, _| {
            t.update(|cx| {
                let ed = cx.editor();
                let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
                ed.show_buffer(view, b);
                ed.views[view].sels.set(0, ned_text::Selection::at(2));
                cx.edit(b).unwrap().insert(0, "a").unwrap();
                crate::files::context::new_file_meta_of(cx.editor(), b);
                assert_eq!(cx.editor().views[view].sels.primary().head, 3);
                cx.edit(b).unwrap().insert(0, "b").unwrap();
                Seen::of(cx.editor(), b).unwrap();
                assert_eq!(cx.editor().views[view].sels.primary().head, 4);
            });
        });
    }

    #[test]
    fn a_late_deletion_for_the_old_name_does_not_delete_the_new_one() {
        crate::files::visit::tests::with_file("sync-rename", async |t, b, path, _| {
            let seen = t.update(|cx| Seen::of(cx.editor(), b).unwrap());
            let to = path.with_extension("new");
            std::fs::rename(path, &to).unwrap();
            t.update(|cx| crate::files::visit::renamed(cx, b, to));
            assert!(matches!(
                gone(&t.core, b, &seen, false).unwrap(),
                Checked::Unchanged
            ));
            t.read(|ed| assert!(state(ed, b).unwrap().stat.is_some()));
        });
    }

    #[test]
    fn a_conflict_changes_the_disk_fingerprint_but_not_the_buffers_stamp() {
        crate::files::visit::tests::with_file("sync-accepted", async |t, b, path, cancel| {
            let stamp = || t.read(|ed| FileStamp::of(ed.buffers.get(b).unwrap()));
            let before = stamp();
            t.update(|cx| {
                cx.edit(b).unwrap().insert(0, "mine ").unwrap();
                commit_buffer(cx, b);
            });
            std::fs::write(path, "other\n").unwrap();
            ned_platform::test_tools::set_modified(path, before.stat.unwrap().0).unwrap();
            assert_eq!(check_contents(&t.core, b).await.unwrap(), Checked::Conflict);
            let disk = t.read(|ed| {
                let sync = state(ed, b).unwrap();
                assert!(sync.disk_differs());
                sync.fingerprint()
            });
            assert_ne!(disk, before.fingerprint);
            assert_eq!(stamp(), before);
            conflict::resolve(&t.core, b, conflict::Resolution::TakeDisk, cancel)
                .await
                .unwrap();
            assert_eq!(stamp().fingerprint, disk);
            t.read(|ed| assert!(!state(ed, b).unwrap().disk_differs()));
        });
    }

    #[test]
    fn a_missing_file_during_replacement_is_checked_when_the_writer_finishes() {
        crate::files::visit::tests::with_file("sync-replacement", async |t, b, path, _| {
            let pending = t.update(|cx| queue(cx, false));
            let seen = t.update(|cx| Seen::of(cx.editor(), b).unwrap());
            let dir = seen.canonical.as_deref().unwrap_or(path).parent().unwrap();
            let guard = t.update(|cx| replacing_files(cx, dir));
            assert_eq!(gone(&t.core, b, &seen, false).unwrap(), Checked::Unchanged);
            assert_eq!(pending.pop(), None);
            drop(guard);
            assert_eq!(pending.pop(), Some(b));
            t.read(|ed| assert!(!state(ed, b).unwrap().not_on_disk()));
        });
    }

    #[test]
    fn a_missing_file_cannot_verify_a_cached_conflict_during_checkout() {
        crate::files::visit::tests::with_file("sync-conflict", async |t, b, path, cancel| {
            t.update(|cx| {
                cx.edit(b).unwrap().insert(0, "mine ").unwrap();
                commit_buffer(cx, b);
            });
            std::fs::write(path, "theirs").unwrap();
            assert_eq!(check_contents(&t.core, b).await.unwrap(), Checked::Conflict);
            let _guard = t.update(|cx| replacing_files(cx, path.parent().unwrap()));
            std::fs::remove_file(path).unwrap();
            for action in [conflict::Resolution::TakeDisk, conflict::Resolution::Merge] {
                assert!(matches!(
                    conflict::resolve(&t.core, b, action, cancel).await,
                    Err(CmdError::User(_))
                ));
                t.read(|ed| {
                    let buf = ed.buffers.get(b).unwrap();
                    assert_eq!(buf.text(), &Text::from("mine saved\n"));
                    assert!(buf.modified() && state(ed, b).unwrap().conflict().is_some());
                });
            }
        });
    }

    #[test]
    fn an_absence_delivered_after_checkout_waits_for_a_fresh_check() {
        crate::files::visit::tests::with_file("sync-late-replacement", async |t, b, path, _| {
            let pending = t.update(|cx| queue(cx, false));
            let before = t.update(|cx| Seen::of(cx.editor(), b).unwrap());
            let guard = t.update(|cx| replacing_files(cx, path.parent().unwrap()));
            let during = t.update(|cx| Seen::of(cx.editor(), b).unwrap());
            drop(guard);
            assert_eq!(pending.pop(), None);
            assert_eq!(gone(&t.core, b, &before, false).unwrap(), Checked::Unchanged);
            assert_eq!(gone(&t.core, b, &during, true).unwrap(), Checked::Unverified);
            assert_eq!(pending.pop(), Some(b));
            t.read(|ed| assert!(!state(ed, b).unwrap().not_on_disk()));
        });
    }

    #[test]
    fn a_late_deletion_does_not_clear_a_newer_conflict() {
        crate::files::visit::tests::with_file("sync-late-deletion", async |t, b, path, _| {
            t.update(|cx| {
                cx.edit(b).unwrap().insert(0, "mine ").unwrap();
                commit_buffer(cx, b);
            });
            let seen = t.update(|cx| Seen::of(cx.editor(), b).unwrap());
            std::fs::write(path, "written again").unwrap();
            assert_eq!(check(&t.core, b).await.unwrap(), Checked::Conflict);
            assert_eq!(gone(&t.core, b, &seen, false).unwrap(), Checked::Unchanged);
            t.read(|ed| assert!(state(ed, b).unwrap().conflict().is_some()));
        });
    }

    #[test]
    fn a_slower_check_cannot_put_back_an_old_stamp_for_the_same_bytes() {
        crate::files::visit::tests::with_file("sync-old-stamp", async |t, b, path, cancel| {
            let seen = t.update(|cx| Seen::of(cx.editor(), b).unwrap());
            let old = seen.stat.clone().unwrap();
            let bytes = std::fs::read(path).unwrap();
            let by = (Attribution::External, SystemTime::now());
            let found = examine(seen, old, (&bytes, None), by, cancel).unwrap();
            ned_platform::test_tools::set_modified(path, SystemTime::now() - 10 * RACY).unwrap();
            let new = t.core.services().vfs.stat(path).await.unwrap();
            assert_eq!(check(&t.core, b).await.unwrap(), Checked::Unchanged);
            t.update(|cx| {
                settle(cx, b, found);
            });
            t.read(|ed| assert_eq!(state(ed, b).unwrap().stat.as_ref(), Some(&new)));
        });
    }

    #[test]
    fn a_write_report_during_a_read_keeps_the_matching_draft_modified() {
        crate::files::visit::tests::with_file("sync-reported", async |t, b, path, cancel| {
            t.update(|cx| {
                cx.edit(b).unwrap().insert(0, "mine ").unwrap();
                commit_buffer(cx, b);
            });
            let pending = t.update(|cx| queue(cx, false));
            std::fs::write(path, "mine saved\n").unwrap();
            let seen = t.update(|cx| Seen::of(cx.editor(), b).unwrap());
            let stat = t.core.services().vfs.stat(path).await.unwrap();
            let by = (Attribution::External, SystemTime::now());
            let found = examine(seen, stat, (b"mine saved\n", None), by, cancel).unwrap();
            std::fs::write(path, "other\n").unwrap();
            let written = change(path.to_str().unwrap(), ChangeKind::Modified);
            t.core.services().watch.inject(batch(vec![written]));
            assert_eq!(pending.pop(), Some(b));
            assert_eq!(t.update(|cx| settle(cx, b, found)), Checked::Unverified);
            assert_eq!(pending.pop(), Some(b));
            assert_eq!(check(&t.core, b).await.unwrap(), Checked::Conflict);
            t.read(|ed| {
                let buffer = ed.buffers.get(b).unwrap();
                assert!(buffer.modified());
                assert_eq!(buffer.text(), &Text::from("mine saved\n"));
            });
        });
    }

    #[test]
    fn a_write_report_during_a_read_invalidates_a_matching_conflict() {
        crate::files::visit::tests::with_file("sync-banner", async |t, b, path, cancel| {
            t.update(|cx| {
                cx.edit(b).unwrap().insert(0, "mine ").unwrap();
                commit_buffer(cx, b);
            });
            std::fs::write(path, "other\n").unwrap();
            assert_eq!(check_contents(&t.core, b).await.unwrap(), Checked::Conflict);
            let sides = t.read(|ed| conflict::Sides::of(ed.buffers.get(b).unwrap(), state(ed, b).unwrap()));
            let seen = t.update(|cx| Seen::of(cx.editor(), b).unwrap());
            let stat = seen.stat.clone().unwrap();
            let by = (Attribution::External, SystemTime::now());
            let found = examine(seen, stat, (b"other\n", None), by, cancel).unwrap();
            std::fs::write(path, "newer\n").unwrap();
            let written = change(path.to_str().unwrap(), ChangeKind::Modified);
            t.core.services().watch.inject(batch(vec![written]));
            t.read(|ed| assert!(sides.check(ed.buffers.get(b).unwrap()).is_err()));
            assert_eq!(t.update(|cx| settle(cx, b, found)), Checked::Unverified);
        });
    }

    #[test]
    fn a_lost_write_needs_a_byte_check_even_with_the_same_stamp() {
        crate::files::visit::tests::with_file("sync-handoff", async |t, b, path, _| {
            let then = SystemTime::now() - 10 * RACY;
            ned_platform::test_tools::set_modified(path, then).unwrap();
            assert_eq!(check(&t.core, b).await.unwrap(), Checked::Unchanged);
            std::fs::write(path, "other\n").unwrap();
            ned_platform::test_tools::set_modified(path, then).unwrap();
            assert_eq!(check(&t.core, b).await.unwrap(), Checked::Unchanged);
            let pending = t.update(|cx| queue(cx, false));
            t.core.services().watch.inject(FsBatch {
                changes: Vec::new(),
                rescan: true,
            });
            assert_eq!(pending.pop(), Some(b));
            assert_eq!(check(&t.core, b).await.unwrap(), Checked::Reloaded);
            t.read(|ed| assert!(!state(ed, b).unwrap().unread()));
        });
    }

    #[test]
    fn a_report_during_a_save_makes_the_next_check_read() {
        crate::files::visit::tests::with_file("sync-held", async |t, b, path, _| {
            let then = SystemTime::now() - 10 * RACY;
            let set_then = || ned_platform::test_tools::set_modified(path, then).unwrap();
            set_then();
            assert_eq!(check(&t.core, b).await.unwrap(), Checked::Unchanged);
            t.update(|cx| save_started(cx.editor(), b, SystemTime::now()));
            std::fs::write(path, "other\n").unwrap();
            set_then();
            let stat = t.core.services().vfs.stat(path).await.unwrap();
            assert!(settled(&stat));
            t.read(|ed| assert_eq!(state(ed, b).unwrap().stat.as_ref(), Some(&stat)));
            // Drive both queued checks here so the background task cannot reload the file first.
            let pending = t.update(|cx| queue(cx, false));
            let written = change(path.to_str().unwrap(), ChangeKind::Modified);
            t.core.services().watch.inject(batch(vec![written]));
            assert_eq!(pending.pop(), Some(b));
            assert_eq!(check(&t.core, b).await.unwrap(), Checked::Unchanged);
            // Simulate a failed save so the deferred check still sees the external write.
            t.update(|cx| save_ended(cx, b, None));
            assert_eq!(pending.pop(), Some(b));
            assert_eq!(check(&t.core, b).await.unwrap(), Checked::Reloaded);
            t.read(|ed| {
                let text = ed.buffers.get(b).unwrap().text();
                assert_eq!(text.slice(0..text.len()).to_string(), "other\n");
            });
        });
    }

    #[test]
    fn another_bom_choice_during_save_still_needs_a_write() {
        crate::files::visit::tests::with_file("sync-bom", async |t, b, path, cancel| {
            t.update(|cx| {
                let ed = cx.editor();
                let sync = state(ed, b).unwrap();
                let written = Synced {
                    text: sync.base.clone(),
                    form: sync.disk,
                    stat: sync.stat.clone(),
                    hash: sync.fingerprint,
                };
                save_started(ed, b, SystemTime::now());
                ed.buffers.get_mut(b).unwrap().set_meta(TextMeta {
                    bom: true,
                    ..written.form.meta
                });
                save_ended(cx, b, Some(written));
            });
            crate::files::save::save(&t.core, b, cancel).await.unwrap();
            assert!(std::fs::read(path).unwrap().starts_with(&[0xef, 0xbb, 0xbf]));
        });
    }

    #[test]
    fn bytes_too_large_to_display_are_not_a_known_revision() {
        crate::files::visit::tests::with_file("sync-too-raw", async |t, b, path, _| {
            std::fs::write(path, "changed").unwrap();
            let stat = t.core.services().vfs.stat(path).await.unwrap();
            t.update(|cx| {
                let seen = Seen::of(cx.editor(), b).unwrap();
                let found = Found {
                    path: path.to_owned(),
                    stat: stat.clone(),
                    hash: 17,
                    hash_prefix: None,
                    disk: Disk::TooRaw("too large".into()),
                    change: DiskChange {
                        by: Attribution::External,
                        at: SystemTime::now(),
                        clock: None,
                    },
                    plan: None,
                    version: seen.version,
                    generation: seen.generation,
                    observed: seen.observed,
                    reports: seen.reports,
                };
                assert!(matches!(settle(cx, b, found), Checked::Unverified));
                let sync = state(cx.editor(), b).unwrap();
                assert_eq!(sync.stat, seen.stat);
                assert_eq!(sync.unverified, Some(stat));
            });
        });
    }

    #[test]
    fn a_pending_host_does_not_hold_back_another_hosts_next_poll() {
        let file = |path: &str| Polled {
            name: RemoteName::parse(Path::new(path)).unwrap(),
            seen: None,
            resolve: false,
            buffer: BufferId::default(),
        };
        let batch = || vec![file("/ssh:slow:/a"), file("/ssh:fast:/b")];
        let fast = batch()[1].name.key();
        let mut active = FxHashSet::default();
        assert_eq!(ready_hosts(batch(), &mut active).len(), 2);
        active.remove(&fast);
        let ready = ready_hosts(batch(), &mut active);
        assert_eq!(ready.len(), 1);
        assert!(ready.contains_key(&fast));
    }

    fn show_host_file(cx: &mut Cx<'_>, b: BufferId, now: Instant) -> ViewId {
        let path = PathBuf::from("/ssh:host:/file");
        cx.editor()
            .buffers
            .get_mut(b)
            .unwrap()
            .file
            .as_mut()
            .unwrap()
            .path = path.clone();
        super::renamed(cx, b, &path);
        let ed = cx.editor();
        let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
        ed.show_buffer(view, b);
        // Simulate a program host without opening a real connection.
        sync_mut(ed, b).unwrap().watch.as_mut().unwrap().poll = RemoteName::parse(&path);
        ed.ext.get_or_default::<HostPolls>();
        poll_windows(ed, [view].into_iter(), now);
        view
    }

    #[test]
    fn showing_a_file_without_a_probe_allows_one_reconnect_per_return() {
        crate::files::visit::tests::with_file("sync-return", async |t, b, _, _| {
            t.update(|cx| {
                let now = cx.services().clock.now();
                let view = show_host_file(cx, b, now);
                let ed = cx.editor();
                let mut files = polled_files(ed);
                assert!(begin_poll(ed, &mut files));
                monitoring_stopped(ed, &files);
                assert_eq!(
                    ed.messages.last().map(AsRef::as_ref),
                    Some("Cannot reconnect to host. File monitoring has stopped.")
                );
                for (_, callback) in ed.timers.take_due(now + REMOTE_POLL) {
                    cx.fire(&callback, Vec::new(), None);
                }
                let ed = cx.editor();
                assert!(ed.ext.get::<HostPolls>().unwrap().timer.is_none());
                poll_windows(ed, [view].into_iter(), now);
                assert!(
                    polled_files(ed).is_empty(),
                    "a failed connection is not a new visit"
                );
                poll_windows(ed, std::iter::empty(), now);
                poll_windows(ed, [view].into_iter(), now);
                let mut files = polled_files(ed);
                assert!(begin_poll(ed, &mut files));
            });
        });
    }

    #[test]
    fn a_delayed_return_cannot_open_a_hidden_or_rebound_file() {
        crate::files::visit::tests::with_file("sync-delayed", async |t, b, _, _| {
            t.update(|cx| {
                let now = cx.services().clock.now();
                let view = show_host_file(cx, b, now);
                let pending = queue(cx, true);
                requeue(cx, b);
                let ed = cx.editor();
                let mut files = polled_files(ed);
                assert_eq!(files.len(), 1);
                poll_windows(ed, std::iter::empty(), now);
                assert!(!begin_poll(ed, &mut files));
                assert!(files.is_empty());
                assert_eq!(pending.pop(), Some(b), "an explicit check stays queued");

                poll_windows(ed, [view].into_iter(), now);
                let mut files = polled_files(ed);
                assert_eq!(files.len(), 1);
                ed.buffers.get_mut(b).unwrap().file.as_mut().unwrap().path = "/ssh:other:/file".into();
                assert!(!begin_poll(ed, &mut files));
                assert!(files.is_empty());
            });
        });
    }

    #[test]
    fn a_poll_during_checkout_does_not_queue_an_unrestricted_check() {
        crate::files::visit::tests::with_file("sync-poll-checkout", async |t, b, _, _| {
            let (pending, guard) = t.update(|cx| {
                let now = cx.services().clock.now();
                show_host_file(cx, b, now);
                (queue(cx, true), replacing_files(cx, Path::new("/ssh:host:/")))
            });
            let seen = t.update(|cx| Seen::of(cx.editor(), b).unwrap());
            let result = ssh::poll_files(async { gone(&t.core, b, &seen, false) }).await;
            assert_eq!(result.unwrap(), Checked::Unchanged);
            drop(guard);
            assert_eq!(pending.pop(), None);
            t.read(|ed| assert!(!state(ed, b).unwrap().not_on_disk()));
        });
    }

    #[test]
    fn a_poll_during_save_does_not_queue_an_unrestricted_check() {
        crate::files::visit::tests::with_file("sync-poll-save", async |t, b, _, _| {
            let pending = t.update(|cx| {
                let now = cx.services().clock.now();
                show_host_file(cx, b, now);
                save_started(cx.editor(), b, SystemTime::now());
                queue(cx, true)
            });
            assert_eq!(
                ssh::poll_files(check(&t.core, b)).await.unwrap(),
                Checked::Unchanged
            );
            t.update(|cx| save_ended(cx, b, None));
            assert_eq!(pending.pop(), None);
        });
    }

    #[test]
    fn a_link_on_a_polled_host_is_polled_by_its_own_name() {
        crate::files::visit::tests::with_file("sync-host-poll", async |t, b, _, _| {
            let visited = PathBuf::from("/ssh:host:/project/current");
            t.update(|cx| {
                let file = cx.editor().buffers.get_mut(b).unwrap().file.as_mut().unwrap();
                file.path = visited.clone();
                file.canonical = Some(PathBuf::from("/ssh:host:/project/a"));
                let synced = Synced {
                    text: Text::default(),
                    form: FileForm::default(),
                    stat: None,
                    hash: None,
                };
                loaded(cx, b, synced, false);
                let watch = state(cx.editor(), b).unwrap().watch.as_ref().unwrap();
                assert_eq!(watch.path, visited);
            });
        });
    }

    fn change(path: &str, kind: ChangeKind) -> ned_platform::watch::FsChange {
        ned_platform::watch::FsChange {
            path: PathBuf::from(path),
            kind,
        }
    }

    fn renamed(from: &str, to: &str) -> ned_platform::watch::FsChange {
        change(
            to,
            ChangeKind::Renamed {
                from: PathBuf::from(from),
            },
        )
    }

    fn batch(changes: Vec<ned_platform::watch::FsChange>) -> FsBatch {
        FsBatch {
            changes,
            rescan: false,
        }
    }

    #[test]
    fn a_restored_picture_cancels_a_move_already_being_checked() {
        crate::files::visit::tests::with_file("picture-backup", async |t, b, path, _| {
            let backup = path.with_extension("bak");
            t.update(|cx| crate::image::show(cx.editor(), b, crate::image::Display::fit(path)));
            std::fs::rename(path, &backup).unwrap();
            let stat = t.core.services().vfs.stat(&backup).await.unwrap();
            let watch = &t.core.services().watch;
            let name = path.to_str().unwrap();
            watch.inject(batch(vec![renamed(name, backup.to_str().unwrap())]));
            let moved = t.read(|ed| picture_move(ed, b).unwrap());
            std::fs::write(path, "new").unwrap();
            watch.inject(batch(vec![change(name, ChangeKind::Created)]));
            t.update(|cx| follow_picture(cx, b, &moved, Some(stat)));
            assert_eq!(t.read(|ed| ed.buffers.visiting(path)), Some(b));
        });
    }

    #[test]
    fn a_late_picture_move_needs_the_last_revision_even_after_deletion() {
        crate::files::visit::tests::with_file("picture-late", async |t, b, path, _| {
            let to = path.with_extension("new");
            t.update(|cx| crate::image::show(cx.editor(), b, crate::image::Display::fit(path)));
            std::fs::rename(path, &to).unwrap();
            assert_eq!(check(&t.core, b).await.unwrap(), Checked::Deleted);
            let stat = t.core.services().vfs.stat(&to).await.unwrap();
            let report = || {
                let moved = renamed(path.to_str().unwrap(), to.to_str().unwrap());
                t.core.services().watch.inject(batch(vec![moved]));
                t.read(|ed| picture_move(ed, b).unwrap())
            };
            let mut reused = stat.clone();
            reused.len += 1;
            let moved = report();
            t.update(|cx| follow_picture(cx, b, &moved, Some(reused)));
            assert_eq!(t.read(|ed| ed.buffers.visiting(path)), Some(b));
            let moved = report();
            t.update(|cx| follow_picture(cx, b, &moved, Some(stat)));
            assert_eq!(t.read(|ed| ed.buffers.visiting(&to)), Some(b));
        });
    }

    #[test]
    fn a_save_by_renaming_the_file_away_does_not_move_it() {
        let watched = Path::new("/p/a.svg");
        let emacs = batch(vec![
            renamed("/p/a.svg", "/p/a.svg~"),
            change("/p/a.svg", ChangeKind::Created),
            change("/p/a.svg", ChangeKind::Modified),
        ]);
        assert_eq!(renamed_away(&emacs, watched), None);
        let back = batch(vec![
            renamed("/p/a.svg", "/p/b.svg"),
            renamed("/p/b.svg", "/p/a.svg"),
        ]);
        assert_eq!(renamed_away(&back, watched), None);
        let after = batch(vec![
            change("/p/a.svg", ChangeKind::Modified),
            renamed("/p/a.svg", "/p/b.svg"),
        ]);
        assert_eq!(renamed_away(&after, watched), Some(PathBuf::from("/p/b.svg")));
    }
}
