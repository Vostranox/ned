// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Saving. A file waits for its settings before the `buffer.pre_save` hooks.
//! Save As runs those hooks on a private copy with the destination's settings.
//! Take the snapshot after hooks finish and hold the buffer's turn until the write completes.
//! The saved version is the snapshot's, so edits made while the save ran keep the buffer modified.

use std::cell::Cell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::SystemTime;

use ned_base::{BufferId, CancelToken, ErrorKind, InvocationId, Kinded, Prio, Version};
use ned_platform::dirs::Dirs;
use ned_platform::fs::atomic::Astray;
use ned_platform::fs::privileged::{SUPERUSER, elevation_helps, is_refusal};
use ned_platform::fs::ssh::is_remote;
use ned_platform::fs::{
    Bytes, Expect, FileId, FileKind, SaveRequest, SavedFile, Stat, if_present, not_as_expected, save_copies,
};
use ned_text::{PreparedChange, Text};
use rustc_hash::FxHashMap;
use tokio::sync::{Mutex, OwnedMutexGuard, oneshot, watch};
use xxhash_rust::xxh3::{Xxh3Default, xxh3_128};

use super::attribution::{Claimant, claim};
use super::conflict::Sides;
use super::context;
use super::diff::FileChange;
use super::encoding::FileForm;
use super::io_reason;
use super::privileged::{self, Written, write_as_root};
use super::sync::{self, Checked, FileSync, Synced};
use super::visit::{self, shown};
use crate::buffer::BufferFlags;
use crate::buffer::lifecycle::{KeepUnsaved, KeptFrom, OwnText};
use crate::command::args::{ArgSpec, ArgValue, cancellable};
use crate::command::def::CmdError;
use crate::cx::{AsyncCx, UndoStep};
use crate::edit::commit::commit_buffer;
use crate::edit::{Caps, EditError, Origin, check_prepared};
use crate::editor::StartupInfo;
use crate::event::bus::run_all;
use crate::event::kinds::EventKind;
use crate::prompt::choice::{self, QUESTION_MAP};
use crate::prompt::{Asker, KeyAnswer, ask, ask_file_in, history, read_choice};
use crate::redisplay::modeline::RunningActivity;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::waits::EntryGuard;
use crate::{Buffer, Cx, Editor, TaskScope};

/// Gives the file index the path just written. By the time `buffer.saved` runs,
/// the buffer can have changed files or closed.
#[derive(Clone, Copy)]
pub struct OnFileSaved(pub fn(&mut Cx<'_>, &Path));

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Saved {
    Written,
    Unchanged,
}

/// A hook outside a command can itself launch a command with a new invocation.
#[derive(Clone, Copy)]
struct HookOwner(Option<InvocationId>);

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum BindingResult {
    #[default]
    Bound,
    Failed,
}

#[derive(Default)]
struct SaveQueue {
    last_binding: Rc<Cell<(u64, BindingResult)>>,
    turn: Arc<Mutex<()>>,
    owner: Rc<Cell<Option<InvocationId>>>,
    hooks: Rc<SaveHooks>,
}

/// Record the buffer, not its current owner. A queued save can reach the hooks while
/// another invocation is still waiting for the same turn.
#[derive(Default)]
struct SaveWaits(Vec<(InvocationId, BufferId)>);

impl SaveWaits {
    fn begin(cx: &mut Cx<'_>, buffer: BufferId) -> Result<Option<EntryGuard>, CmdError> {
        let caller = cx.runtime().segment.get();
        let ed = cx.editor();
        let mut pending = vec![buffer];
        let mut seen = Vec::new();
        while let Some(next) = pending.pop() {
            let Some(HookOwner(owner)) = ed
                .buffers
                .get(next)
                .and_then(|b| b.ext.get::<SaveQueue>())
                .and_then(|q| q.hooks.owner.get())
            else {
                continue;
            };
            if owner == caller || (next == buffer && (owner.is_none() || caller.is_none())) {
                return Err(CmdError::user(
                    "A buffer.pre_save hook cannot save the buffer it runs for",
                ));
            }
            if let Some(owner) = owner
                && !seen.contains(&owner)
                && let Some(waits) = ed.ext.get::<Self>()
            {
                seen.push(owner);
                pending.extend(waits.0.iter().filter_map(|&(id, b)| (id == owner).then_some(b)));
            }
        }
        let Some(id) = caller else { return Ok(None) };
        let edge = (id, buffer);
        ed.ext.get_or_default::<Self>().0.push(edge);
        Ok(Some(EntryGuard::new(cx, move |cx| {
            let waits = &mut cx.editor().ext.get_or_default::<Self>().0;
            if let Some(i) = waits.iter().position(|&wait| wait == edge) {
                waits.swap_remove(i);
            }
        })))
    }
}

/// Exclusive access from before the save snapshot until the write and saved mark are complete.
pub struct SaveTurn {
    _guard: OwnedMutexGuard<()>,
    owner: Rc<Cell<Option<InvocationId>>>,
    last_binding: Rc<Cell<(u64, BindingResult)>>,
    waited_for_failed_binding: bool,
    binding: Option<BindingResult>,
    hooks: Rc<SaveHooks>,
}

// Publish the last Save As result in queue order, even when the caller stops
// waiting for a detached write. A later successful binding supersedes a failure.
impl Drop for SaveTurn {
    fn drop(&mut self) {
        self.owner.set(None);
        if let Some(result) = self.binding {
            self.last_binding.set((self.last_binding.get().0 + 1, result));
        }
    }
}

/// Save As holds the turn while it looks up the destination, before it snapshots the text.
pub fn save_in_progress(buffer: &Buffer) -> bool {
    buffer
        .ext
        .get::<SaveQueue>()
        .is_some_and(|queue| queue.turn.try_lock().is_err())
}

/// A Save launched from its own question would hold the answer while waiting for the turn.
pub fn at_save_prompt(ed: &Editor, inv: &crate::Invocation) -> bool {
    let Some(asker) = inv.prompt.and_then(|id| crate::prompt::buffer::asker_inv(ed, id)) else {
        return false;
    };
    ed.buffers
        .get(inv.buffer)
        .and_then(|b| b.ext.get::<SaveQueue>())
        .is_some_and(|queue| queue.owner.get() == Some(asker))
}

/// Independent commands can queue behind a hook. A recursive save would wait on itself.
pub async fn save_turn(core: &AsyncCx, buffer: BufferId, cancel: &CancelToken) -> Result<SaveTurn, CmdError> {
    let (source, turn, owner, hooks, last_binding) = core
        .update(|cx| {
            let ed = cx.editor();
            let source = ed.buffers.get(buffer)?.ext.get::<context::SaveSource>();
            let buffer = source.map_or(buffer, |s| s.0);
            let b = ed.buffers.get_mut(buffer)?;
            let queue = b.ext.get_or_default::<SaveQueue>();
            Some((
                buffer,
                Arc::clone(&queue.turn),
                Rc::clone(&queue.owner),
                Rc::clone(&queue.hooks),
                Rc::clone(&queue.last_binding),
            ))
        })?
        .ok_or_else(|| CmdError::user("No such buffer"))?;
    let prior = last_binding.get().0;
    // Saving a partial buffer would overwrite the unread tail of the file.
    visit::wait_loaded(core, buffer, cancel).await?;
    cancel.check()?;
    let guard = match Arc::clone(&turn).try_lock_owned() {
        Ok(guard) => guard,
        Err(_) => {
            let _waiting = core.update(|cx| SaveWaits::begin(cx, source))??;
            cancellable(cancel, turn.lock_owned()).await?
        }
    };
    let (latest, result) = last_binding.get();
    owner.set(core.runtime().segment.get());
    Ok(SaveTurn {
        _guard: guard,
        owner,
        hooks,
        waited_for_failed_binding: prior != latest && result == BindingResult::Failed,
        last_binding,
        binding: None,
    })
}

/// All names for a file share a lock. Fall back to the path when no file ID is available.
#[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
enum TurnKey {
    File(FileId),
    Name(PathBuf),
}

#[derive(Default)]
struct WriteTurns(FxHashMap<TurnKey, Weak<Mutex<()>>>);

impl WriteTurns {
    fn lock(&mut self, key: TurnKey) -> Arc<Mutex<()>> {
        if let Some(turn) = self.0.get(&key).and_then(Weak::upgrade) {
            return turn;
        }
        let turn = Arc::new(Mutex::new(()));
        self.0.insert(key, Arc::downgrade(&turn));
        turn
    }

    fn active(ed: &mut Editor) -> &mut Self {
        let turns = ed.ext.get_or_default::<Self>();
        turns.0.retain(|_, turn| turn.strong_count() > 0);
        turns
    }
}

pub struct WriteTurn {
    _held: OwnedMutexGuard<()>,
}

async fn acquire(lock: Arc<Mutex<()>>, cancel: &CancelToken) -> Result<WriteTurn, CmdError> {
    Ok(WriteTurn {
        _held: cancellable(cancel, lock.lock_owned()).await?,
    })
}

pub async fn write_turn(
    core: &AsyncCx,
    path: &Path,
    stat: Option<&Stat>,
    cancel: &CancelToken,
) -> Result<WriteTurn, CmdError> {
    let key = stat
        .and_then(|stat| stat.id)
        .map_or_else(|| TurnKey::Name(path.to_path_buf()), TurnKey::File);
    let lock = core.update(|cx| WriteTurns::active(cx.editor()).lock(key))?;
    acquire(lock, cancel).await
}

/// Holds the turns of files being moved or removed. Saves can see the file before the move or
/// the empty name after it. Take both keys once each, in the same order for every caller.
pub async fn write_turns<'a>(
    core: &AsyncCx,
    files: impl IntoIterator<Item = (&'a Path, Option<&'a Stat>)>,
    cancel: &CancelToken,
) -> Result<Vec<WriteTurn>, CmdError> {
    let mut keys = Vec::new();
    for (path, stat) in files {
        keys.push(TurnKey::Name(path.to_owned()));
        if let Some(id) = stat.and_then(|stat| stat.id) {
            keys.push(TurnKey::File(id));
        }
    }
    keys.sort_unstable();
    keys.dedup();
    let locks = core.update(|cx| {
        let turns = WriteTurns::active(cx.editor());
        keys.into_iter().map(|key| turns.lock(key)).collect::<Vec<_>>()
    })?;
    let mut turns = Vec::with_capacity(locks.len());
    for lock in locks {
        turns.push(acquire(lock, cancel).await?);
    }
    Ok(turns)
}

/// `-Q` keeps safety copies in the runtime directory to avoid persistent state.
pub(crate) fn copies(ed: &Editor) -> Option<PathBuf> {
    let bare = ed.ext.get::<StartupInfo>().is_some_and(|info| info.bare);
    let dirs = ed.ext.get::<Dirs>()?;
    Some(save_copies::dir(if bare { dirs.runtime() } else { dirs.state() }))
}

pub fn request(core: &AsyncCx, expect: Expect) -> Result<SaveRequest, CmdError> {
    Ok(SaveRequest {
        expect,
        copies: core.read(|r| copies(r.editor()))?,
        ..SaveRequest::default()
    })
}

/// A text write must not replace encrypted bytes or create a plaintext file
/// through a dangling link. Recheck after any prompts and save hooks.
pub async fn check_text_destination(
    core: &AsyncCx,
    path: &Path,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    if is_remote(path) {
        return Ok(());
    }
    if super::local_gpg(path)
        || cancellable(cancel, sync::dangling_referent(&*core.services().vfs, path))
            .await?
            .as_deref()
            .is_some_and(super::local_gpg)
    {
        return Err(CmdError::failed(
            ErrorKind::PermissionDenied,
            &"ned cannot encrypt text for a .gpg file",
        ));
    }
    Ok(())
}

/// Hold the turn until the file system answers, even if the caller goes away.
pub async fn write_in_turn(
    core: &AsyncCx,
    path: &Path,
    turn: WriteTurn,
    data: Bytes,
    request: SaveRequest,
) -> io::Result<SavedFile> {
    let vfs = Arc::clone(&core.services().vfs);
    let path = path.to_owned();
    uncut(core, async move {
        let saved = vfs.save(&path, data, &request).await;
        drop(turn);
        saved
    })
    .await
    .unwrap_or_else(|_| Err(io::ErrorKind::Interrupted.into()))
}

pub async fn write_file(
    core: &AsyncCx,
    path: &Path,
    data: Bytes,
    request: SaveRequest,
) -> io::Result<SavedFile> {
    let stat = core.services().vfs.stat(path).await.ok();
    let turn = write_turn(core, path, stat.as_ref(), &CancelToken::detached())
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    write_in_turn(core, path, turn, data, request).await
}

pub struct FileEdit<'a> {
    path: &'a Path,
    original: Option<(Stat, Bytes)>,
}

impl<'a> FileEdit<'a> {
    /// Read the file, treating a missing name as empty.
    pub async fn read(core: &AsyncCx, path: &'a Path) -> Result<Self, CmdError> {
        let vfs = &core.services().vfs;
        let failed = |err: io::Error| CmdError::user(format!("Cannot read {}: {err}", shown(path)));
        let original = match if_present(vfs.stat(path).await).map_err(failed)? {
            Some(stat) => if_present(vfs.read(path).await)
                .map_err(failed)?
                .map(|bytes| (stat, bytes)),
            None => None,
        };
        Ok(Self { path, original })
    }

    /// If another writer got there first, read again and redo the edit once.
    pub async fn apply<T>(
        mut self,
        core: &AsyncCx,
        edit: impl Fn(&[u8]) -> Result<(Option<Bytes>, T), CmdError>,
    ) -> Result<T, CmdError> {
        let mut retried = false;
        loop {
            let stat = self.original.as_ref().map(|(stat, _)| stat);
            let bytes = self.original.as_ref().map(|(_, bytes)| bytes.as_ref());
            let (data, result) = edit(bytes.unwrap_or_default())?;
            let Some(data) = data else {
                return Ok(result);
            };
            let request = SaveRequest {
                create_parents: true,
                expected_hash: bytes.map(xxh3_128),
                ..request(core, Expect::of(stat))?
            };
            let turn = write_turn(core, self.path, stat, &CancelToken::detached()).await?;
            match write_in_turn(core, self.path, turn, data, request).await {
                Ok(_) => return Ok(result),
                Err(err) if !retried && not_as_expected(&err) => {
                    retried = true;
                    self = Self::read(core, self.path).await?;
                }
                Err(err) => {
                    return Err(CmdError::user(format!(
                        "Cannot write {}: {err}",
                        shown(self.path)
                    )));
                }
            }
        }
    }
}

#[derive(Clone)]
struct WritesInFlight(Rc<watch::Sender<usize>>);

impl Default for WritesInFlight {
    fn default() -> Self {
        Self(Rc::new(watch::Sender::new(0)))
    }
}

struct InFlight(WritesInFlight);

impl InFlight {
    fn begin(ed: &mut Editor) -> Result<Self, CmdError> {
        // A save can still be encoding or waiting for its turn when exit checks the count.
        if ed.ending() {
            return Err(CmdError::Cancelled);
        }
        let writes = ed.ext.get_or_default::<WritesInFlight>().clone();
        writes.0.send_modify(|running| *running += 1);
        Ok(Self(writes))
    }

    async fn run<T: 'static>(
        self,
        core: &AsyncCx,
        write: impl Future<Output = T> + 'static,
    ) -> Result<T, CmdError> {
        let (done, ended) = oneshot::channel();
        core.spawn(TaskScope::Detached, "file.write", async move {
            let result = write.await;
            drop(self);
            let _ = done.send(result);
        });
        ended.await.map_err(|_| CmdError::Cancelled)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.0.send_modify(|running| *running -= 1);
    }
}

/// The write outlives its caller and exit waits for it.
pub async fn uncut<T: 'static>(
    core: &AsyncCx,
    write: impl Future<Output = T> + 'static,
) -> Result<T, CmdError> {
    let in_flight = core.update(|cx| InFlight::begin(cx.editor()))??;
    in_flight.run(core, write).await
}

pub fn writing(ed: &Editor) -> bool {
    ed.ext
        .get::<WritesInFlight>()
        .is_some_and(|writes| *writes.0.borrow() > 0)
}

pub fn writing_buffer(ed: &Editor) -> Option<&str> {
    ed.buffers.iter().find_map(|(id, b)| {
        sync::state(ed, id)
            .is_some_and(|s| s.saving > 0)
            .then(|| b.name().as_ref())
    })
}

/// The editor stays usable while writes finish. Ask exit questions afterwards.
pub async fn writes_ended(core: &AsyncCx) -> Result<(), CmdError> {
    let writes = core.update(|cx| cx.editor().ext.get_or_default::<WritesInFlight>().clone())?;
    // The sender lives in `writes`, so the wait can only end with no write left.
    let _ = writes.0.subscribe().wait_for(|running| *running == 0).await;
    Ok(())
}

/// The final break supplied by a save stays outside snippet fields.
pub struct FinalNewline(pub Version, pub ned_text::NodeIx, pub &'static str);

pub(crate) fn note_final_newline(b: &mut Buffer, cs: &ned_text::ChangeSet, during: Option<InvocationId>) {
    let eol = b.form().text_eol().line_break();
    if let Some(edit) = cs.edits().last()
        && edit.at.end == cs.len_before()
        && &*edit.text == eol
        && let Some(owner) = b.ext.get::<SaveQueue>().and_then(|q| q.hooks.owner.get())
        && owner.0 == during
    {
        b.ext
            .insert(FinalNewline(b.version(), b.history().current(), eol));
    }
}

#[derive(Default)]
struct SaveHooks {
    owner: Cell<Option<HookOwner>>,
    cleanup: Cell<Option<(FileForm, PreparedChange)>>,
}

/// A Save As hook already edits a private copy. For a live visit keep the
/// prepared edits with this save until we know the write succeeded.
pub fn stage_cleanup(cx: &mut Cx<'_>, buffer: BufferId, change: PreparedChange) -> Result<(), EditError> {
    let ed = cx.editor();
    let b = ed.buffers.get(buffer).ok_or(EditError::NoBuffer)?;
    let Some(queue) = b.ext.get::<SaveQueue>().filter(|q| q.hooks.owner.get().is_some()) else {
        return cx.edit(buffer)?.apply_prepared(change);
    };
    let hooks = Rc::clone(&queue.hooks);
    let form = b.form();
    check_prepared(ed, buffer, &change)?;
    if !change.changes.is_empty() {
        hooks.cleanup.set(Some((form, change)));
    }
    Ok(())
}

struct HooksRunning(Rc<SaveHooks>);

impl HooksRunning {
    fn start(core: &AsyncCx, turn: &SaveTurn) -> HooksRunning {
        turn.hooks
            .owner
            .set(Some(HookOwner(core.runtime().segment.get())));
        HooksRunning(Rc::clone(&turn.hooks))
    }
}

impl Drop for HooksRunning {
    fn drop(&mut self) {
        self.0.owner.set(None);
        self.0.cleanup.set(None);
    }
}

struct SaveAs {
    text: Text,
    source: Option<PathBuf>,
    generation: Option<u64>,
    context: context::FileContext,
    version: Version,
    before: FileForm,
    form: FileForm,
    change: Option<PreparedChange>,
}

impl SaveAs {
    async fn prepare(core: &AsyncCx, stage: context::Stage, cancel: &CancelToken) -> Result<Self, CmdError> {
        let version = stage.version;
        let (context, form, text, edits) = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(stage.buffer);
            let copy = ed.buffers.get(stage.buffer).ok_or(CmdError::Cancelled)?;
            let edits = (copy.version() != Version::ZERO)
                .then(|| (stage.text.clone(), copy.text().clone(), copy.changes().clone()));
            let context = context::context(ed, stage.buffer)
                .cloned()
                .ok_or(CmdError::Cancelled)?;
            Ok::<_, CmdError>((context, copy.form(), copy.text().clone(), edits))
        })??;
        let change = if let Some((old, result, log)) = edits {
            // Reuse the hooks' exact edits for cursor mapping. A long chain
            // of hooks can exceed the history retained by the change log.
            core.services()
                .cpu
                .run(Prio::Interactive, cancel.clone(), move |cancel| {
                    let changes = match log.since(Version::ZERO) {
                        Some(changes) => changes,
                        None => super::diff::reload_change(&old, &result, cancel)?,
                    };
                    Ok::<_, CmdError>((!changes.is_empty()).then(|| PreparedChange {
                        base: version,
                        inverse: changes.invert(&old),
                        changes,
                        result,
                    }))
                })
                .await??
        } else {
            None
        };
        Ok(Self {
            context,
            version,
            text,
            source: stage.source,
            generation: stage.generation,
            before: stage.before,
            form,
            change,
        })
    }

    fn publish(self, cx: &mut Cx<'_>, buffer: BufferId, path: &Path) -> Option<Version> {
        let saved = match self.change {
            None => Some(self.version),
            Some(change) => publish_change(cx, buffer, change, None),
        };
        visit::bind_saved_file(cx, buffer, path);
        // The draft is already on disk. Destination options must not initialize its format again.
        if let Some(sync) = sync::sync_mut(cx.editor(), buffer) {
            sync.seen_on_disk = true;
        }
        context::bind_saved(cx, buffer, self.context);
        saved
    }
}

/// Typing during I/O leaves no undo node for the staged disk text.
fn publish_change(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    change: PreparedChange,
    step: Option<UndoStep>,
) -> Option<Version> {
    check_prepared(cx.editor(), buffer, &change).ok()?;
    cx.edit_in_step(buffer, Origin::User, Caps::empty(), step)
        .ok()?
        .apply_prepared(change)
        .ok()?;
    commit_buffer(cx, buffer)
}

enum SaveEdit {
    Cleanup {
        change: PreparedChange,
        draft: Text,
        step: Option<UndoStep>,
    },
    Restore(FileChange),
}

struct Snapshot<'a> {
    edit: Option<Box<SaveEdit>>,
    before: FileForm,
    text: Text,
    form: FileForm,
    version: Version,
    /// A conflict resolution can supersede the snapshot without changing the file.
    generation: Option<u64>,
    /// A command can only write its own edit, even after encoding and waiting for the file.
    guard: Option<&'a EditedFile>,
    target: WriteTarget,
    save_as: Option<SaveAs>,
    /// The user agreed to replace a write-protected file. Its contents still have to match.
    replace_protected: bool,
}

/// Cancelling a save cannot recall a write. Releasing its turn early could let the older write land last.
pub async fn save(core: &AsyncCx, buffer: BufferId, cancel: &CancelToken) -> Result<Saved, CmdError> {
    save_with_receipt(core, buffer, cancel)
        .await
        .map(Saved::from_receipt)
}

/// Overwrite approval covers only the bytes behind the banner when the question opened.
pub async fn save_interactive(core: &AsyncCx, buffer: BufferId, asker: Asker) -> Result<Saved, CmdError> {
    let conflict = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed.buffers.get(buffer)?;
        let sync = b.ext.get::<FileSync>()?;
        sync.conflict()?;
        if !b.unsaved_file() || sync.is_raw() {
            return None;
        }
        Some((b.file.as_ref()?.path.clone(), DiskVersion::seen(sync)?))
    })?;
    let cancel = asker.cancel.clone();
    let Some((path, version)) = conflict else {
        return save(core, buffer, &cancel).await;
    };
    let prompt = format!("{} changed on disk; save anyway? ", shown(&path));
    let approval = WriteTarget::ask(core, &path, version, asker, prompt)
        .await?
        .ok_or_else(|| CmdError::user("Canceled"))?;
    save_approved(core, buffer, &cancel, approval, None).await
}

struct Approval {
    target: WriteTarget,
    restore: Option<Box<(Sides, FileChange)>>,
}

pub(super) async fn save_approved(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
    target: WriteTarget,
    restore: Option<Box<(Sides, FileChange)>>,
) -> Result<Saved, CmdError> {
    let approval = Approval { target, restore };
    let saved = save_checked(core, buffer, cancel, None, None, Some(approval)).await?;
    Ok(match saved {
        SaveOutcome::Written(_) => Saved::Written,
        SaveOutcome::Unchanged(_) | SaveOutcome::Skipped => Saved::Unchanged,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct Receipt {
    pub path: PathBuf,
    pub version: Version,
    /// The number of encoded bytes written, zero for a file already clean.
    pub bytes: usize,
    pub(crate) echo: Option<Arc<str>>,
    /// Metadata returned by this write, before any later watcher or save.
    stat: Option<Stat>,
}

impl Saved {
    fn from_receipt(receipt: Option<Receipt>) -> Self {
        if receipt.is_some() {
            Self::Written
        } else {
            Self::Unchanged
        }
    }
}

/// Saves as in [`save`], returning the written snapshot's identity or `None` for an unchanged file.
pub async fn save_with_receipt(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
) -> Result<Option<Receipt>, CmdError> {
    save_buffer(core, buffer, cancel, None).await
}

/// Saves the file a client requested. Even a clean save waits for the file system, so the
/// reply uses the revision from the check that found the buffer clean.
pub async fn save_for_client(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
) -> Result<Receipt, CmdError> {
    let mut guard = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let mut edit = EditedFile::of(ed.buffers.get(buffer)?)?;
        edit.existed = None;
        Some(edit)
    })?;
    save_checked(core, buffer, cancel, None, guard.as_mut(), None)
        .await?
        .receipt()
        .ok_or(CmdError::Cancelled)
}

// Save As writes the visible text and ends scratch recovery when it binds the file.
pub(super) fn check_close_draft(b: &Buffer) -> Result<(), CmdError> {
    if b.scratch_draft().is_some() && &b.recovery_text() != b.text() {
        return Err(CmdError::user("Go back to your draft before saving"));
    }
    Ok(())
}

/// Saves before closing. Returns false to keep the document open if a later edit missed the snapshot.
pub async fn save_for_close(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    let scratch = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed
            .buffers
            .get(buffer)
            .ok_or_else(|| CmdError::user("No such buffer"))?;
        check_close_draft(b)?;
        Ok::<_, CmdError>(b.unsaved_scratch().then(|| b.dir.clone()))
    })??;
    if let Some(dir) = scratch {
        let mut destination = ask_destination(core, buffer, cancel, &dir).await?;
        destination.for_close = true;
        save_as(core, buffer, destination, cancel).await?;
    } else {
        save(core, buffer, cancel).await?;
    }
    Ok(core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let clean = ed.buffers.get(buffer).is_some_and(|b| !b.unsaved_file());
        if !clean {
            ed.message("Buffer changed during save; kept open");
        }
        clean
    })?)
}

pub struct Destination {
    path: PathBuf,
    asker: Asker,
    for_close: bool,
}

/// One version of a file. A privileged read can return the bytes without a stat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskVersion {
    stat: Option<Stat>,
    hash: u128,
    hash_prefix: Option<usize>,
}

impl DiskVersion {
    pub fn stat(&self) -> Option<&Stat> {
        self.stat.as_ref()
    }

    /// The bytes a file buffer last accepted. An open conflict has no such version.
    pub fn synced(sync: &FileSync) -> Option<Self> {
        if sync.conflict().is_some() {
            return None;
        }
        Self::seen(sync)
    }

    pub(super) fn seen(sync: &FileSync) -> Option<Self> {
        Some(Self {
            stat: sync.stat.clone(),
            hash: sync.fingerprint?,
            hash_prefix: sync.hash_prefix,
        })
    }

    pub fn written(saved: &SavedFile) -> Self {
        Self {
            stat: Some(saved.stat.clone()),
            hash: saved.hash,
            hash_prefix: None,
        }
    }

    /// A file read in parts. Feed exactly the bytes shown, in order.
    pub fn reading(stat: Stat) -> FileRead {
        FileRead {
            stat,
            hash: Xxh3Default::new(),
        }
    }

    pub async fn read(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<Option<Self>, CmdError> {
        let Some(stat) = destination_stat(core, path, cancel).await? else {
            return Ok(None);
        };
        if stat.kind != FileKind::File {
            return Err(unreadable(path));
        }
        let read = core.services().vfs.read_max(path, visit::MAX_TEXT_BYTES - 1);
        let bytes = cancellable(cancel, read).await?.map_err(|_| unreadable(path))?;
        Ok(Some(
            core.services()
                .cpu
                .run(Prio::Interactive, cancel.clone(), move |_| Self::of(stat, &bytes))
                .await?,
        ))
    }

    /// The file at `stat` with the given bytes. Hash large files on a worker.
    pub fn of(stat: Stat, bytes: &[u8]) -> Self {
        Self {
            stat: Some(stat),
            hash: xxh3_128(bytes),
            hash_prefix: None,
        }
    }
}

pub struct FileRead {
    stat: Stat,
    hash: Xxh3Default,
}

impl FileRead {
    pub fn update(&mut self, part: &[u8]) {
        self.hash.update(part);
    }

    pub fn finish(self) -> DiskVersion {
        DiskVersion {
            stat: Some(self.stat),
            hash: self.hash.digest128(),
            hash_prefix: None,
        }
    }
}

/// Approval is for the version in an overwrite question or a conflict resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Basis {
    Absent,
    Synced(DiskVersion),
    Approved(DiskVersion),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteTarget {
    path: PathBuf,
    basis: Basis,
}

impl WriteTarget {
    pub fn synced(path: &Path, version: Option<DiskVersion>) -> Self {
        Self {
            path: path.to_owned(),
            basis: version.map_or(Basis::Absent, Basis::Synced),
        }
    }

    fn version(&self) -> Option<&DiskVersion> {
        match &self.basis {
            Basis::Absent => None,
            Basis::Synced(v) | Basis::Approved(v) => Some(v),
        }
    }

    /// A question about a conflict covers only that conflict, for as long as it stays open.
    fn allows(&self, sync: &FileSync) -> bool {
        if !sync.follows(&self.path) {
            return false;
        }
        match &self.basis {
            Basis::Approved(v) => sync.conflict().is_some() && DiskVersion::seen(sync).as_ref() == Some(v),
            Basis::Absent | Basis::Synced(_) => sync.conflict().is_none(),
        }
    }

    pub fn stat(&self) -> Option<&Stat> {
        self.version()?.stat()
    }

    async fn ask(
        core: &AsyncCx,
        path: &Path,
        version: DiskVersion,
        asker: Asker,
        prompt: String,
    ) -> Result<Option<Self>, CmdError> {
        let spec = ArgSpec::YesNo {
            prompt: prompt.into(),
        };
        if ask(core, asker, &spec, None).await? != ArgValue::Bool(true) {
            return Ok(None);
        }
        Ok(Some(Self::approved(path, version)))
    }

    pub(super) fn approved(path: &Path, version: DiskVersion) -> Self {
        Self {
            path: path.to_owned(),
            basis: Basis::Approved(version),
        }
    }

    /// Asks before overwriting anything but the bytes the view read. Returns `None` if declined.
    pub async fn confirm(
        core: &AsyncCx,
        path: &Path,
        source: Option<&DiskVersion>,
        asker: Asker,
        question: impl FnOnce() -> String,
    ) -> Result<Option<Self>, CmdError> {
        let checking = preparing(core, path, &asker.cancel)?;
        let now = DiskVersion::read(core, path, &asker.cancel).await?;
        drop(checking);
        Self::confirm_version(core, path, source, now, asker, question).await
    }

    pub async fn confirm_version(
        core: &AsyncCx,
        path: &Path,
        source: Option<&DiskVersion>,
        now: Option<DiskVersion>,
        asker: Asker,
        question: impl FnOnce() -> String,
    ) -> Result<Option<Self>, CmdError> {
        let Some(now) = now else {
            return Ok(Some(Self::synced(path, None)));
        };
        if Some(&now) == source && !pending_conflict(core, path, now.stat.as_ref(), &asker.cancel).await? {
            return Ok(Some(Self::synced(path, Some(now))));
        }
        Self::ask(core, path, now, asker, question()).await
    }

    /// Takes the file's turn and checks its name again. The file system checks the contents under this
    /// same lock, at publication.
    pub async fn lock(
        &self,
        core: &AsyncCx,
        cancel: &CancelToken,
    ) -> Result<(WriteTurn, SaveRequest), CmdError> {
        let turn = write_turn(core, &self.path, self.stat(), cancel).await?;
        let request = self.checked(core, cancel).await?;
        if !matches!(self.basis, Basis::Approved(_))
            && pending_conflict(core, &self.path, self.stat(), cancel).await?
        {
            return Err(changed_on_disk(&self.path));
        }
        Ok((turn, request))
    }

    async fn checked(&self, core: &AsyncCx, cancel: &CancelToken) -> Result<SaveRequest, CmdError> {
        let expect = if self.version().is_some() && self.stat().is_none() {
            // Only the privileged helper can see this file.
            Expect::Any
        } else {
            if destination_stat(core, &self.path, cancel).await?.as_ref() != self.stat() {
                return Err(choose_again(&self.path));
            }
            Expect::of(self.stat())
        };
        Ok(SaveRequest {
            expected_hash: self.version().map(|v| v.hash),
            hash_prefix: self.version().and_then(|v| v.hash_prefix),
            ..request(core, expect)?
        })
    }
}

/// A view can share a file with a text buffer, including through a second name.
async fn pending_conflict(
    core: &AsyncCx,
    path: &Path,
    stat: Option<&Stat>,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    let Some(buffer) = visit::showing(core, path, stat, cancel).await? else {
        return Ok(false);
    };
    Ok(core.read(|r| sync::state(r.editor(), buffer).is_some_and(|s| s.conflict().is_some()))?)
}

fn unreadable(path: &Path) -> CmdError {
    CmdError::user(format!("{} changed on disk and could not be read", shown(path)))
}

/// Keep visiting the old file until the new one is safely written.
pub async fn save_as(
    core: &AsyncCx,
    buffer: BufferId,
    destination: Destination,
    cancel: &CancelToken,
) -> Result<Saved, CmdError> {
    save_buffer(core, buffer, cancel, Some(destination))
        .await
        .map(Saved::from_receipt)
}

/// Keep quit directed at the save while it checks the file, runs formatters or encodes text.
fn preparing(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<RunningActivity, CmdError> {
    if let Some(inv) = core.invocation() {
        core.update(|cx| cx.gate().show_worker(inv.id))?;
    }
    let text = format!("Preparing to save {}", shown(path));
    RunningActivity::begin_for(core, "save", text, Some(cancel))
}

/// Resolves a Save As name before an earlier save can change the buffer directory.
pub fn write_path(
    core: &AsyncCx,
    buffer: BufferId,
    asker: Asker,
    path: PathBuf,
) -> Result<Destination, CmdError> {
    let path = core
        .read(|r| {
            let b = r.editor().buffers.get(buffer)?;
            Some(resolve_write_path(
                b,
                &path,
                b.file.as_ref().map(|f| f.path.as_path()),
            ))
        })?
        .ok_or_else(|| CmdError::user("No such buffer"))?;
    Ok(Destination {
        path,
        asker,
        for_close: false,
    })
}

pub fn resolve_write_path(b: &crate::Buffer, path: &Path, file: Option<&Path>) -> PathBuf {
    let mut path = visit::resolve_path(&b.dir, path);
    if ned_platform::path::Style::HOST.ends_with_separator(&path) {
        let name = file
            .and_then(Path::file_name)
            .unwrap_or_else(|| std::ffi::OsStr::new(b.name().as_ref()));
        path.push(name);
    }
    path
}

/// Only the holder of the save turn knows which path the buffer now visits.
async fn confirm_destination(
    core: &AsyncCx,
    buffer: BufferId,
    destination: Destination,
) -> Result<WriteTarget, CmdError> {
    let Destination { path, asker, .. } = destination;
    let checking = preparing(core, &path, &asker.cancel)?;
    let now = DiskVersion::read(core, &path, &asker.cancel).await?;
    check_owner(core, buffer, &path, now.as_ref(), &asker.cancel).await?;
    drop(checking);
    WriteTarget::confirm_version(core, &path, None, now, asker, || {
        format!("File {} exists; overwrite?", shown(&path))
    })
    .await?
    .ok_or_else(|| CmdError::user("Canceled"))
}

pub(super) fn clean_visit(b: &Buffer) -> bool {
    !save_in_progress(b)
        && !b.unsaved_file()
        && b.ext.get::<KeepUnsaved>().is_none()
        && !b.flags.intersects(BufferFlags::LOADING | BufferFlags::CONFLICT)
        && b.open_tx().is_none_or(|tx| tx.is_empty())
        && b.ext.get::<FileSync>().is_some_and(|s| s.saving == 0)
}

pub(super) fn can_redirect(b: &Buffer, replacing: Option<u128>) -> bool {
    clean_visit(b)
        && b.ext.get::<FileSync>().is_some_and(|s| {
            // A deletion leaves the buffer clean. Only the bytes approved for
            // replacement, or a never-saved empty draft, may be discarded.
            (!s.seen_on_disk && b.text().is_empty())
                || (replacing.is_some() && sync::FileStamp::of(b).fingerprint == replacing)
        })
}

async fn check_owner(
    core: &AsyncCx,
    buffer: BufferId,
    path: &Path,
    version: Option<&DiskVersion>,
    cancel: &CancelToken,
) -> Result<Option<(BufferId, PathBuf)>, CmdError> {
    visit::recheck_alias(core, path, cancel).await?;
    let referent = if version.is_none() && !is_remote(path) {
        let vfs = &*core.services().vfs;
        Some(
            cancellable(cancel, async {
                match sync::dangling_referent(vfs, path).await {
                    Some(real) => real,
                    None => sync::resolve_parent(vfs, path.to_owned()).await,
                }
            })
            .await?,
        )
    } else {
        None
    };
    let named = visit::showing(core, path, version.and_then(DiskVersion::stat), cancel).await?;
    core.update(|cx| {
        let ed = cx.editor();
        let named = named.filter(|&id| id != buffer);
        let real = referent
            .as_deref()
            .and_then(|path| ed.buffers.visiting(path))
            .filter(|&id| id != buffer);
        let Some(other) = named.or(real) else {
            return Ok(None);
        };
        ed.flush(other);
        let b = ed.buffers.get(other).ok_or(CmdError::Cancelled)?;
        if real.is_some_and(|id| id != other) || !can_redirect(b, version.map(|v| v.hash)) {
            return Err(CmdError::user(format!(
                "{} is in use by another buffer",
                shown(path)
            )));
        }
        Ok(b.file.as_ref().map(|file| (other, file.path.clone())))
    })?
}

pub(super) async fn destination_stat(
    core: &AsyncCx,
    path: &Path,
    cancel: &CancelToken,
) -> Result<Option<Stat>, CmdError> {
    let stat = cancellable(cancel, core.services().vfs.stat(path)).await?;
    ned_platform::fs::if_present(stat)
        .map_err(|err| CmdError::user(format!("Cannot check {}: {err}", shown(path))))
}

/// An earlier queued save may already have given the buffer a file name.
async fn first_destination(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
) -> Result<Option<Destination>, CmdError> {
    let Some(dir) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed.buffers.get(buffer)?;
        (b.file.is_none()
            && (b.flags.contains(BufferFlags::UNTITLED)
                || (b.ext.get::<OwnText>().is_some() && b.modified())))
        .then(|| b.dir.clone())
    })?
    else {
        return Ok(None);
    };
    ask_destination(core, buffer, cancel, &dir).await.map(Some)
}

async fn ask_destination(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
    dir: &Path,
) -> Result<Destination, CmdError> {
    let asker =
        Asker::for_task(core, cancel.clone())?.ok_or_else(|| CmdError::user("No window for Save As"))?;
    let spec = ArgSpec::File {
        prompt: Arc::from("Write file: "),
        must_exist: false,
        dir_only: false,
    };
    let ArgValue::Path(path) = ask_file_in(core, asker.clone(), &spec, dir, history::FILES).await? else {
        return Err(CmdError::user("No file name"));
    };
    write_path(core, buffer, asker, path)
}

/// Keep the source's access limit even after a deletion invalidates its disk version.
pub fn source_mode(b: &Buffer) -> Option<u32> {
    match &b.file {
        Some(file) => file.stat.as_ref().map(|stat| stat.mode),
        None => b.ext.get::<OwnText>().map(|source| source.mode),
    }
}

/// Commands and Lua must agree on which views can be unlocked. A raw
/// working file can still be edited before choosing its encoding.
pub fn check_editable(b: &Buffer) -> Result<(), CmdError> {
    if b.is_decrypted() || crate::compare::base::raw_base(b) {
        if b.ext.get::<crate::files::marks::GitText>().is_some() {
            return Err(CmdError::user(
                "The index is read-only because this text cannot be staged without loss",
            ));
        }
        check_encoding(b)?;
    }
    Ok(())
}

/// Text saves and in-memory hex views must never encode a raw display as file bytes.
pub fn check_encoding(b: &Buffer) -> Result<(), CmdError> {
    if b.is_decrypted() {
        return Err(CmdError::user(
            "Decrypted buffers are read-only. Ned cannot encrypt a save.",
        ));
    }
    if !crate::compare::base::raw(b) {
        return Ok(());
    }
    if b.file.is_some() {
        return Err(CmdError::user(format!(
            "{} shows its bytes raw: \\[file.set_encoding] reopens it in its encoding before a save",
            b.name()
        )));
    }
    let message = if &*b.props.kind == "archive" {
        r"Cannot encode a raw view. Extract with \<archive>\[archive.extract] in the archive listing."
    } else {
        "Cannot encode a raw view. Extract the original bytes instead."
    };
    Err(CmdError::user(message))
}

async fn save_buffer(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
    destination: Option<Destination>,
) -> Result<Option<Receipt>, CmdError> {
    let outcome = save_checked(core, buffer, cancel, destination, None, None).await?;
    Ok(match outcome {
        SaveOutcome::Written(receipt) => Some(receipt),
        SaveOutcome::Unchanged(_) | SaveOutcome::Skipped => None,
    })
}

pub struct SaveGuard<'a> {
    pub path: &'a Path,
    /// The applied edit. Save hooks advance this to the version a retry may save.
    pub version: Version,
    pub form: Option<FileForm>,
    /// Set when the edit depends on the file still being present or still absent.
    pub existed: Option<bool>,
}

/// The file and revision a command read. Only its own edits advance the revision.
#[derive(Clone, Debug)]
pub struct EditedFile {
    pub buffer: BufferId,
    path: PathBuf,
    canonical: Option<PathBuf>,
    aliases: Vec<PathBuf>,
    pub version: Version,
    form: Option<FileForm>,
    existed: Option<bool>,
    /// A replacement reviewed as UTF-8 bytes must keep both its input and output exact.
    verbatim: Option<Box<DiskVersion>>,
}

impl EditedFile {
    pub fn of(b: &Buffer) -> Option<Self> {
        let file = b.file.as_ref()?;
        let exists = file.stat.is_some() || b.ext.get::<FileSync>().is_some_and(|s| !s.not_on_disk());
        Some(Self {
            buffer: b.id,
            path: file.path.clone(),
            canonical: file.canonical.clone(),
            aliases: Vec::new(),
            version: b.version(),
            form: None,
            existed: Some(exists),
            verbatim: None,
        })
    }

    /// A visit can merge a requested name into a buffer open under another one.
    pub fn include(&mut self, name: &Path) {
        if name != self.path && !self.aliases.iter().any(|alias| alias == name) {
            self.aliases.push(name.to_owned());
        }
    }

    pub fn still_visits(&self, b: &Buffer) -> bool {
        b.id == self.buffer
            && b.file
                .as_ref()
                .is_some_and(|file| file.path == self.path && file.canonical == self.canonical)
    }

    pub fn current(&self, b: &Buffer) -> bool {
        self.still_visits(b) && b.version() == self.version && self.form.is_none_or(|form| b.form() == form)
    }

    /// The version only advances on commit. An open transaction can already
    /// contain newer text that a save or history jump must leave alone.
    pub fn at_commit(&self, b: &Buffer) -> bool {
        self.current(b) && b.open_tx().is_none()
    }

    fn matches(&self, core: &AsyncCx) -> Result<bool, CmdError> {
        Ok(core.read(|r| {
            r.editor()
                .buffers
                .get(self.buffer)
                .is_some_and(|b| self.current(b))
        })?)
    }

    /// Checks the names on disk. A link may have moved before the watch reports it.
    pub async fn check_names(&self, core: &AsyncCx, cancel: &CancelToken) -> Result<(), CmdError> {
        cancel.check()?;
        let vfs = &core.services().vfs;
        if let Some(real) = &self.canonical
            && cancellable(cancel, vfs.canonicalize(&self.path))
                .await?
                .as_ref()
                .ok()
                != Some(real)
        {
            return Err(changed_on_disk(&self.path));
        }
        for name in &self.aliases {
            if let Some(real) = &self.canonical
                && cancellable(cancel, vfs.canonicalize(name)).await?.as_ref().ok() == Some(real)
            {
                continue;
            }
            // Hard links have different canonical paths.
            let id = cancellable(cancel, vfs.stat(&self.path))
                .await?
                .ok()
                .and_then(|s| s.id);
            if id.is_none() || cancellable(cancel, vfs.stat(name)).await?.ok().and_then(|s| s.id) != id {
                return Err(changed_on_disk(name));
            }
        }
        Ok(())
    }

    /// Saves only this edit, without permission to overwrite a conflict.
    pub async fn save(self, core: &AsyncCx, cancel: &CancelToken) -> Result<Saved, CmdError> {
        self.save_with_stat(core, cancel).await.map(|(saved, _)| saved)
    }

    pub(crate) async fn save_with_stat(
        mut self,
        core: &AsyncCx,
        cancel: &CancelToken,
    ) -> Result<(Saved, Option<Stat>), CmdError> {
        cancel.check()?;
        match self.try_save(core, cancel).await? {
            SaveOutcome::Written(receipt) => Ok((Saved::Written, receipt.stat)),
            SaveOutcome::Unchanged(_) => Ok((Saved::Unchanged, None)),
            SaveOutcome::Skipped => Err(CmdError::user("The buffer changed meanwhile; try again")),
        }
    }

    async fn try_save(&mut self, core: &AsyncCx, cancel: &CancelToken) -> Result<SaveOutcome, CmdError> {
        if !self.matches(core)? {
            return Ok(SaveOutcome::Skipped);
        }
        // Keep the full save future out of commands that also carry an edit and its rollback.
        Box::pin(save_checked(core, self.buffer, cancel, None, Some(self), None)).await
    }
}

/// The unsaved text behind a hex view. A missing hash can only stand for a never-saved file.
#[derive(Clone, Debug)]
pub struct HexSource {
    file: EditedFile,
    stamp: u64,
    hash: Option<u128>,
}

impl HexSource {
    pub fn of(b: &Buffer) -> Option<Self> {
        let mut file = EditedFile::of(b)?;
        let sync = b.ext.get::<FileSync>()?;
        if sync.conflict().is_some() || (sync.seen_on_disk && sync.fingerprint.is_none()) {
            return None;
        }
        file.form = Some(b.form());
        Some(Self {
            file,
            stamp: b.text().stamp(),
            hash: sync.fingerprint,
        })
    }

    fn current<'a>(&self, ed: &'a mut Editor) -> Option<&'a Buffer> {
        ed.flush(self.file.buffer);
        let b = ed.buffers.get(self.file.buffer)?;
        let sync = b.ext.get::<FileSync>()?;
        (self.file.at_commit(b)
            && b.text().stamp() == self.stamp
            && b.unsaved_file()
            && !b.flags.intersects(BufferFlags::LOADING | BufferFlags::READ_ONLY)
            && !b.has_span_guards()
            && !save_in_progress(b)
            && !sync.is_raw()
            && sync.conflict().is_none()
            && sync.unverified.is_none()
            && sync.seen_on_disk == self.hash.is_some()
            && sync.fingerprint == self.hash)
            .then_some(b)
    }

    fn apply(
        &self,
        cx: &mut Cx<'_>,
        change: super::diff::FileChange,
        saved: &SavedFile,
        session: Option<u64>,
    ) -> Option<Synced> {
        let id = self.file.buffer;
        self.current(cx.editor())?;
        sync::apply(cx, id, change, crate::edit::Origin::Disk).ok()?;
        let b = cx.editor().buffers.get_mut(id)?;
        b.file.as_mut()?.saved_hash = Some(saved.hash);
        let version = b.version();
        let synced = Synced {
            text: b.text().clone(),
            form: b.form(),
            stat: Some(saved.stat.clone()),
            hash: Some(saved.hash),
        };
        if let Some(serial) = session {
            crate::edit_session::saved(cx.editor(), id, serial, version, saved.hash);
        }
        Some(synced)
    }
}

/// Once the checked write starts, prepare the undoable source edit alongside it.
/// A failed write or a change to the source leaves reconciliation to the watcher.
pub async fn write_hex(
    core: &AsyncCx,
    path: &Path,
    turn: WriteTurn,
    data: Bytes,
    request: SaveRequest,
    source: Option<HexSource>,
) -> Result<SavedFile, CmdError> {
    let update = core.update(|cx| {
        let source = source?;
        let b = source.current(cx.editor())?;
        let (id, version, before, form) = (b.id, b.version(), b.text().clone(), b.form());
        let bytes = data.clone();
        let pool = &cx.services().cpu;
        let job = pool.run(Prio::Interactive, CancelToken::detached(), move |cancel| {
            let (after, meta) = super::encoding::decode_again(&bytes, form).ok()?;
            // Default UTF-8 with LF writes the strictly decoded bytes verbatim.
            if meta != form.meta || (form != FileForm::default() && form.encode(&after).ok()?.0 != bytes) {
                return None;
            }
            super::diff::FileChange::reload(&before, &after, version, cancel).ok()
        });
        sync::save_started(cx.editor(), id, SystemTime::now());
        Some((source, crate::edit_session::saving(cx.editor(), id, path), job))
    })?;
    let written = write_in_turn(core, path, turn, data, request).await;
    if let Some((source, session, job)) = update {
        let ready = match &written {
            Ok(saved) => job.await.ok().flatten().map(|change| (saved, change)),
            Err(_) => None,
        };
        core.update(|cx| {
            let synced = ready.and_then(|(saved, change)| source.apply(cx, change, saved, session));
            sync::save_ended(cx, source.file.buffer, synced);
        })?;
    }
    written.map_err(|err| CmdError::user(format!("Cannot write {}: {err}", shown(path))))
}

/// Saves an applied edit, returning `None` if its buffer changed, closed or moved.
/// On failure the guard includes the save hooks' edits but no edits made during I/O.
pub async fn save_guarded(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
    guard: &mut SaveGuard<'_>,
) -> Result<Option<Receipt>, CmdError> {
    let requested = guard.path;
    save_guarded_for(core, buffer, cancel, guard, requested, None).await
}

/// A request through another name must still reach the visiting file after save hooks run.
/// With a verbatim base, write the edit as UTF-8 without hooks or line ending conversion.
pub async fn save_guarded_for(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
    guard: &mut SaveGuard<'_>,
    requested: &Path,
    verbatim: Option<&DiskVersion>,
) -> Result<Option<Receipt>, CmdError> {
    let Some(mut edit) = core.read(|r| {
        let ed = r.editor();
        let b = ed.buffers.get(buffer)?;
        if b.version() != guard.version || ed.buffers.visiting(guard.path) != Some(buffer) {
            return None;
        }
        EditedFile::of(b)
    })?
    else {
        return Ok(None);
    };
    edit.existed = guard.existed;
    edit.form = guard.form;
    edit.verbatim = verbatim.cloned().map(Box::new);
    edit.include(guard.path);
    edit.include(requested);
    let result = edit.try_save(core, cancel).await;
    guard.version = match &result {
        Ok(SaveOutcome::Written(receipt)) => receipt.version,
        _ => edit.version,
    };
    result.map(SaveOutcome::receipt)
}

enum SaveOutcome {
    Written(Receipt),
    Unchanged(Receipt),
    Skipped,
}

impl SaveOutcome {
    fn receipt(self) -> Option<Receipt> {
        match self {
            Self::Written(receipt) | Self::Unchanged(receipt) => Some(receipt),
            Self::Skipped => None,
        }
    }
}

async fn save_checked(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
    destination: Option<Destination>,
    mut guard: Option<&mut EditedFile>,
    approval: Option<Approval>,
) -> Result<SaveOutcome, CmdError> {
    let (approval, restore) = approval.map_or((None, None), |a| (Some(a.target), a.restore));
    let name = core
        .read(|r| {
            let b = r.editor().buffers.get(buffer)?;
            Some(
                destination
                    .as_ref()
                    .map(|d| &d.path)
                    .or_else(|| guard.as_ref().map(|edit| &edit.path))
                    .or_else(|| b.file.as_ref().map(|f| &f.path))
                    .cloned()
                    .unwrap_or_else(|| PathBuf::from(&**b.name())),
            )
        })?
        .ok_or_else(|| CmdError::user("No such buffer"))?;
    let waiting = preparing(core, &name, cancel)?;
    let mut turn = save_turn(core, buffer, cancel).await?;
    if destination.is_none()
        && let Some(done) = core.read(|r| sync::directory_move(r.editor(), buffer))?
    {
        cancellable(cancel, done.cancelled()).await?;
    }
    turn.binding = destination.as_ref().map(|_| BindingResult::Failed);
    if destination.is_none()
        && guard.is_none()
        && turn.waited_for_failed_binding
        && let Some(current) =
            core.read(|r| Some(r.editor().buffers.get(buffer)?.file.as_ref()?.path.clone()))?
    {
        return Err(CmdError::UserLiteral(
            format!("{} was not saved: Save As did not finish", shown(&current)).into(),
        ));
    }
    // A name or overwrite prompt can now take as long as the user needs.
    drop(waiting);
    if let Some(expected) = &guard
        && !expected.matches(core)?
    {
        return Ok(SaveOutcome::Skipped);
    }
    let destination = match destination {
        None => first_destination(core, buffer, cancel).await?,
        some => some,
    };
    let (path, version, pending, as_root, visited) = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(buffer);
            let b = ed.buffers.get(buffer)?;
            // This buffer's owner will still write to the original target and close the buffer.
            if destination.is_some()
                && b.ext.get::<KeepUnsaved>().is_some()
                && b.ext.get::<KeptFrom>().is_none()
            {
                let message = format!(
                    "{} cannot become a file. Copy the selection with edit.copy_region",
                    b.name()
                );
                return Some(Err(CmdError::UserLiteral(message.into())));
            }
            let sync = b.ext.get::<FileSync>();
            if let Err(e) = check_encoding(b) {
                return Some(Err(e));
            }
            let pending = destination.is_some() || b.modified() || sync.is_some_and(|s| s.meta_changed);
            let path = destination
                .as_ref()
                .map(|d| d.path.as_path())
                .or_else(|| guard.as_ref().map(|edit| edit.path.as_path()))
                .or_else(|| b.file.as_ref().map(|f| f.path.as_path()))?;
            // Save As must never carry root privileges over to another file.
            let as_root = privileged::Privileged::of(b).is_some_and(|mark| mark.path == path);
            let visited = b.file.as_ref().is_some_and(|file| file.path == path);
            Some(Ok((path.to_path_buf(), b.version(), pending, as_root, visited)))
        })?
        .ok_or_else(|| CmdError::user("Buffer is not visiting a file"))??;
    if destination.is_some() || super::local_gpg(&path) {
        check_text_destination(core, &path, cancel).await?;
    }
    let for_close = destination.as_ref().is_some_and(|d| d.for_close);
    let other = match destination {
        Some(destination) if !visited => Some(confirm_destination(core, buffer, destination).await?),
        _ => None,
    };
    let activity = preparing(core, &path, cancel)?;
    if restore.is_none() && !pending && file_exists(core, &path, cancel).await? {
        if let Some(edit) = &guard
            && !edit.aliases.is_empty()
        {
            edit.check_names(core, cancel).await?;
        }
        // The stat and the interrupt can be ready together, the stat polled first.
        cancel.check()?;
        core.update(|cx| cx.editor().message("(No changes need to be saved)"))?;
        return Ok(SaveOutcome::Unchanged(Receipt {
            path,
            version,
            bytes: 0,
            stat: None,
            echo: None,
        }));
    }
    let before = if visited {
        Some(visited_target(core, buffer, &path, approval.as_ref(), cancel).await?)
    } else {
        None
    };
    cancel.check()?;
    context::wait_for_defaults(core, buffer, visited, cancel).await?;
    let stage = if visited {
        None
    } else {
        Some(context::for_save_as(core, buffer, &path, for_close, cancel).await?)
    };
    cancel.check()?;
    let mut cleanup = None;
    if let Some(base) = guard.as_ref().and_then(|edit| edit.verbatim.as_deref()) {
        if before.as_ref().and_then(WriteTarget::version) != Some(base) {
            return Err(changed_on_disk(&path));
        }
    } else if restore.is_none() {
        let _running = HooksRunning::start(core, &turn);
        let working = stage.as_ref().map_or(buffer, |s| s.buffer);
        let before_save = save_hooks(core, working, guard.as_deref_mut());
        if !cancellable(cancel, before_save).await?? {
            return Ok(SaveOutcome::Skipped);
        }
        cleanup = turn.hooks.cleanup.take();
    }
    cancel.check()?;
    let save_as = match stage {
        Some(stage) => Some(SaveAs::prepare(core, stage, cancel).await?),
        None => None,
    };
    // Freeze the hooks' result before permission and disk checks can yield to typing.
    let mut snapshot = core.update(|cx| {
        let step = cx.undo_step();
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed
            .buffers
            .get(buffer)
            .ok_or_else(|| CmdError::user("Buffer is not visiting a file"))?;
        check_encoding(b)?;
        if visited && b.file.as_ref().is_none_or(|file| file.path != path) {
            return Err(CmdError::Cancelled);
        }
        let (text, form, edit) = if let Some(restore) = restore {
            let (sides, plan) = *restore;
            let sync = sides.check(b)?;
            let text = plan.prepared.result.clone();
            (text, sync.disk, Some(SaveEdit::Restore(plan)))
        } else if let Some(staged) = &save_as {
            (staged.text.clone(), staged.form, None)
        } else if let Some((_, change)) = cleanup.filter(|(form, change)| {
            b.form() == *form && b.version() == change.base && b.open_tx().is_none_or(|tx| tx.is_empty())
        }) {
            let text = change.result.clone();
            let edit = SaveEdit::Cleanup {
                draft: b.text().clone(),
                step,
                change,
            };
            (text, b.form(), Some(edit))
        } else {
            (b.text().clone(), b.form(), None)
        };
        Ok::<_, CmdError>(Snapshot {
            text,
            form,
            edit: edit.map(Box::new),
            before: save_as.as_ref().map_or(b.form(), |s| s.before),
            version: save_as.as_ref().map_or_else(|| b.version(), |s| s.version),
            generation: save_as
                .as_ref()
                .map_or_else(|| b.ext.get::<FileSync>().map(|s| s.generation), |s| s.generation),
            guard: guard.as_deref(),
            target: other.or(before).ok_or(CmdError::Cancelled)?,
            save_as,
            replace_protected: false,
        })
    })??;
    snapshot.replace_protected = !as_root && confirm_write_protected(core, &path, cancel).await?;
    // The hooks cannot authorize a different file, even one that appeared empty.
    if visited && snapshot.target != visited_target(core, buffer, &path, approval.as_ref(), cancel).await? {
        return Err(changed_on_disk(&path));
    }
    cancel.check()?;
    if let Some(expected) = snapshot.guard
        && !expected.matches(core)?
    {
        return Ok(SaveOutcome::Skipped);
    }
    write(core, buffer, snapshot, as_root, cancel, (turn, activity))
        .await
        .map(SaveOutcome::Written)
}

/// Advance the guard for hook edits. Stop if another edit lands while a hook waits.
async fn save_hooks(
    core: &AsyncCx,
    buffer: BufferId,
    mut guard: Option<&mut EditedFile>,
) -> Result<bool, CmdError> {
    let mut hooks = std::pin::pin!(run_all(core, EventKind::BufferPreSave, Some(buffer), Vec::new()));
    std::future::poll_fn(|task| {
        if let Some(expected) = &guard
            && !expected.matches(core)?
        {
            return Poll::Ready(Ok(false));
        }
        let result = match hooks.as_mut().poll(task) {
            Poll::Ready(done) => {
                done?;
                Poll::Ready(Ok(true))
            }
            Poll::Pending if guard.is_none() => return Poll::Pending,
            Poll::Pending => Poll::Pending,
        };
        // Finish the hooks' transaction before recording the revision or taking the snapshot.
        core.update(|cx| {
            commit_buffer(cx, buffer);
            if let Some(expected) = &mut guard
                && let Some(b) = cx.editor().buffers.get(buffer)
            {
                expected.version = b.version();
            }
        })?;
        result
    })
    .await
}

/// Recheck sync after each wait. The watcher may have recorded a conflicting fingerprint.
async fn visited_target(
    core: &AsyncCx,
    buffer: BufferId,
    path: &Path,
    approval: Option<&WriteTarget>,
    cancel: &CancelToken,
) -> Result<WriteTarget, CmdError> {
    let stat = match ned_platform::fs::if_present(cancellable(cancel, core.services().vfs.stat(path)).await?)
    {
        Ok(stat) => stat,
        Err(err)
            if err.kind() == io::ErrorKind::PermissionDenied
                && core.read(|r| {
                    privileged::is_privileged(r.editor(), buffer)
                        && sync::state(r.editor(), buffer)
                            .is_some_and(|s| s.stat.is_none() && s.fingerprint.is_some())
                })? =>
        {
            None
        }
        Err(err) => {
            return Err(CmdError::user(format!(
                "Cannot verify {} before saving: {err}",
                shown(path)
            )));
        }
    };
    let check = core.read(|r| {
        sync::state(r.editor(), buffer)
            .is_some_and(|sync| sync.follows(path) && stat.is_some() && (sync.stat != stat || sync.unread()))
    })?;
    let checked = if check {
        cancellable(cancel, sync::check_contents(core, buffer)).await??
    } else {
        Checked::Unchanged
    };
    core.read(|r| {
        let b = r.editor().buffers.get(buffer).ok_or(CmdError::Cancelled)?;
        let sync = b.ext.get::<FileSync>().filter(|s| s.follows(path));
        match checked {
            // A watch can report our own root write. The helper compares the old bytes before writing.
            Checked::ReadDenied
                if privileged::Privileged::of(b).is_some_and(|mark| mark.path == path)
                    && sync.is_some_and(|s| s.stat == stat) => {}
            Checked::Unverified | Checked::ReadDenied => return Err(unreadable(path)),
            Checked::Conflict | Checked::Undecodable => return Err(changed_on_disk(path)),
            _ => {}
        }
        check_encoding(b)?;
        if let Some(approval) = approval {
            if approval.path != path
                || approval.stat() != stat.as_ref()
                || !sync.is_some_and(|s| approval.allows(s))
            {
                return Err(changed_on_disk(path));
            }
            return Ok(approval.clone());
        }
        if sync.is_some_and(|s| s.conflict().is_some()) {
            return Err(changed_on_disk(path));
        }
        let file = sync.and_then(DiskVersion::synced);
        if stat.is_none() && file.as_ref().is_none_or(|f| f.stat.is_some()) {
            return Ok(WriteTarget::synced(path, None));
        }
        if file.as_ref().is_none_or(|f| f.stat != stat) {
            return Err(changed_on_disk(path));
        }
        Ok(WriteTarget::synced(path, file))
    })?
}

pub(super) fn changed_on_disk(path: &Path) -> CmdError {
    CmdError::user(format!("{} changed on disk", shown(path)))
}

fn choose_again(path: &Path) -> CmdError {
    CmdError::user(format!(
        "{} changed on disk; choose the destination again",
        shown(path)
    ))
}

/// A save launched from a prompt returns there.
fn save_asker(core: &AsyncCx, cancel: &CancelToken) -> Result<Option<Asker>, CmdError> {
    let Some(mut asker) = Asker::for_task(core, cancel.clone())? else {
        return Ok(None);
    };
    if let Some(inv) = asker.inv
        && let Some(view) = core.read(|r| {
            let ed = r.editor();
            let prompt = crate::prompt::launch::launched_from(ed, inv)?;
            Some(ed.prompts.get(prompt)?.view)
        })?
    {
        asker.origin = view;
    }
    Ok(Some(asker))
}

/// Renaming over a protected file requires a writable directory. Otherwise let the write
/// fail and offer elevation. Only explicit approval returns `true`.
pub async fn confirm_write_protected(
    core: &AsyncCx,
    path: &Path,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    let vfs = &core.services().vfs;
    let writable = cancellable(cancel, vfs.writable(path)).await?;
    if !matches!(writable, Ok(false)) {
        return Ok(false);
    }
    if let Some(dir) = path.parent()
        && matches!(cancellable(cancel, vfs.writable(dir)).await?, Ok(false))
    {
        return Ok(false);
    }
    const REFUSED: &str = "Attempt to save to a file that you aren't allowed to write";
    let Some(asker) = save_asker(core, cancel)? else {
        return Err(CmdError::user(REFUSED));
    };
    let name = prompt_name(path);
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(format!("File {name} is write-protected; try to save anyway?")),
    };
    match ask(core, asker, &spec, None).await? {
        ArgValue::Bool(true) => Ok(true),
        _ => Err(CmdError::user(REFUSED)),
    }
}

/// Treat unknown as present to avoid rewriting an unmodified buffer.
async fn file_exists(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<bool, CmdError> {
    let stat = cancellable(cancel, core.services().vfs.stat(path)).await?;
    Ok(!matches!(stat, Err(err) if err.kind() == io::ErrorKind::NotFound))
}

struct Write {
    edit: Option<Box<SaveEdit>>,
    buffer: BufferId,
    edit_session: Option<u64>,
    owner: Option<(BufferId, PathBuf)>,
    path: PathBuf,
    bytes: Bytes,
    request: SaveRequest,
    save_as: Option<SaveAs>,
    as_root: bool,
    /// The write runs in a detached task, which cannot look up the caller for the root question.
    asker: Option<Asker>,
    version: Version,
    text: Text,
    /// Present when encoding changed the line breaks without editing the buffer.
    written: Option<Text>,
    form: FileForm,
    /// The buffer's form when the save began. A later choice stays.
    before: FileForm,
    save_turn: SaveTurn,
    _held: (WriteTurn, RunningActivity),
}

async fn write(
    core: &AsyncCx,
    buffer: BufferId,
    snapshot: Snapshot<'_>,
    as_root: bool,
    cancel: &CancelToken,
    (save_turn, activity): (SaveTurn, RunningActivity),
) -> Result<Receipt, CmdError> {
    let Snapshot {
        edit,
        before,
        text,
        form,
        version,
        generation,
        guard,
        target,
        save_as,
        replace_protected,
    } = snapshot;
    let visited = save_as.is_none();
    let path = target.path.as_path();
    let encoded = text.clone();
    let verbatim = guard.is_some_and(|edit| edit.verbatim.is_some());
    let (bytes, written, saved_form) = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            if verbatim {
                return super::encoding::verbatim_utf8(&encoded).map(|(bytes, form)| (bytes, None, form));
            }
            form.encode(&encoded)
                .map(|(bytes, written)| (bytes, written, form.after_save(&encoded)))
        })
        .await?
        .map_err(|err| {
            let message = format!(
                "Could not save {}: {err}; \\[file.set_encoding] chooses another encoding",
                shown(path)
            );
            CmdError::failed(err.kind(), &message)
        })?;
    let turn = write_turn(core, path, target.stat(), cancel).await?;
    check_text_destination(core, path, cancel).await?;
    if let Some(existed) = guard.and_then(|g| g.existed)
        && target.version().is_some() != existed
    {
        return Err(CmdError::user(format!(
            "{} appeared or disappeared on disk",
            shown(path)
        )));
    }
    let mut request = match target.checked(core, cancel).await {
        Err(CmdError::User(_)) if visited => {
            let _ = cancellable(cancel, sync::check_contents(core, buffer)).await?;
            return Err(changed_on_disk(path));
        }
        result => result?,
    };
    // A new file has no name on disk to resolve. Its write requires the path to be absent.
    if let Some(edit) = guard
        && target.version().is_some()
    {
        edit.check_names(core, cancel).await?;
    }
    request.create_parents = request.expect == Expect::Absent;
    request.replace_protected = replace_protected;
    let owner = if visited {
        None
    } else {
        check_owner(core, buffer, path, target.version(), cancel).await?
    };
    cancel.check()?;
    activity.notice(format!("Saving {}", shown(path)).into());
    // Dropping the command cancels the question for root and the search for a helper.
    // A write that has started must still finish.
    let asking = StopOnDrop(cancel.child());
    let asker = save_asker(core, &asking.0)?;
    let (in_flight, edit_session) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?;
        let sync = b.ext.get::<FileSync>();
        let restoring = matches!(edit.as_deref(), Some(SaveEdit::Restore(_)));
        if guard.is_some_and(|edit| !edit.current(b))
            || sync.map(|s| s.generation) != generation
            || (restoring && (b.version() != version || b.form() != before || b.open_tx().is_some()))
        {
            return Err(CmdError::user("The buffer changed meanwhile; try again"));
        }
        let source = save_as.as_ref().map_or(Some(path), |s| s.source.as_deref());
        if b.file.as_ref().map(|f| f.path.as_path()) != source {
            return Err(CmdError::Cancelled);
        }
        if visited && sync.is_some_and(|sync| !target.allows(sync)) {
            return Err(changed_on_disk(path));
        }
        // A normal save can also create a file when the original was deleted.
        request.new_file_most = source_mode(b);

        let in_flight = InFlight::begin(ed)?;
        let now = SystemTime::now();
        claim(ed, path, Claimant::Ned, now);
        sync::save_started(ed, buffer, now);
        Ok((in_flight, crate::edit_session::saving(ed, buffer, path)))
    })??;
    let write = Write {
        buffer,
        edit_session,
        owner,
        path: target.path,
        bytes,
        request,
        before,
        edit,
        save_as,
        as_root,
        asker,
        version,
        text,
        written,
        form: saved_form,
        save_turn,
        _held: (turn, activity),
    };
    let (task, question) = (core.clone(), asking.0.clone());
    in_flight
        .run(core, async move { write_and_end(&task, write, &question).await })
        .await?
}

struct StopOnDrop(CancelToken);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn write_and_end(core: &AsyncCx, mut write: Write, cancel: &CancelToken) -> Result<Receipt, CmdError> {
    let saved = if write.as_root {
        write_as_root(
            core,
            &write.path,
            write.buffer,
            write.bytes.clone(),
            &write.request,
            cancel,
        )
        .await
        .map(|written| (written, false))
    } else {
        write_plain(core, &write, cancel).await
    };
    let (saved, elevated) = match saved {
        Ok(saved) => saved,
        Err(err) => {
            core.update(|cx| sync::save_ended(cx, write.buffer, None))?;
            return Err(match err {
                WriteError::Failed(err) => err,
                WriteError::NotExpected if write.save_as.is_some() => choose_again(&write.path),
                WriteError::NotExpected => {
                    let _ = sync::check_contents(core, write.buffer).await;
                    changed_on_disk(&write.path)
                }
            });
        }
    };
    let Write {
        edit,
        buffer,
        edit_session,
        owner,
        path,
        save_as,
        version,
        text,
        written,
        form,
        before,
        ..
    } = write;
    let rebound = save_as.is_some();
    let stat = saved.stat.clone();
    let (version, echo) = core.update(|cx| {
        let mut draft_source = None;
        let saved_version = if let Some(staged) = save_as {
            let ed = cx.editor();
            let other = ed
                .buffers
                .visiting(&path)
                .or_else(|| {
                    saved
                        .referent
                        .as_deref()
                        .and_then(|real| ed.buffers.visiting(real))
                })
                .or_else(|| {
                    owner.and_then(|(id, name)| (ed.buffers.visiting(&name) == Some(id)).then_some(id))
                });
            if let Some(other) = other.filter(|&id| id != buffer && ed.buffers.get(buffer).is_some()) {
                ed.flush(other);
                if !ed
                    .buffers
                    .get(other)
                    .is_some_and(|b| can_redirect(b, write.request.expected_hash))
                {
                    sync::save_ended(cx, buffer, None);
                    return Err(CmdError::user(format!(
                        "Wrote {}, but another buffer is using it",
                        shown(&path)
                    )));
                }
                visit::redirect(ed, other, buffer);
            }
            staged.publish(cx, buffer, &path)
        } else if let Some(edit) = edit {
            let ed = cx.editor();
            ed.flush(buffer);
            let same_form = ed.buffers.get(buffer).is_some_and(|b| b.form() == before);
            match *edit {
                SaveEdit::Cleanup { change, draft, step } => {
                    let _running = HooksRunning::start(core, &write.save_turn);
                    let published = if same_form {
                        publish_change(cx, buffer, change, step)
                    } else {
                        None
                    };
                    if published.is_none() {
                        draft_source = Some((version, draft));
                    }
                    published
                }
                SaveEdit::Restore(plan) if same_form => sync::apply(cx, buffer, plan, Origin::User)
                    .ok()
                    .and_then(|()| cx.editor().buffers.get(buffer).map(Buffer::version)),
                SaveEdit::Restore(_) => None,
            }
        } else {
            Some(version)
        };
        if write.save_turn.binding.is_some() {
            write.save_turn.binding = Some(BindingResult::Bound);
        }
        let open = if let Some(b) = cx.editor().buffers.get_mut(buffer) {
            b.flags.remove(BufferFlags::UNTITLED);
            if let Some(version) = saved_version {
                b.mark_saved(version);
            } else {
                b.forget_saved();
            }
            if b.form == before && (saved_version.is_some() || rebound) {
                b.form = form;
            }
            if let Some(file) = b.file.as_mut() {
                file.stat.clone_from(&saved.stat);
                file.saved_hash = Some(saved.hash);
                // The file can have been renamed since it was written.
                if saved.referent.is_some() && file.path == path {
                    file.set_canonical(saved.referent);
                }
            }
            true
        } else {
            false
        };
        let text = if let Some(written) = written {
            if let Some(version) = saved_version {
                draft_source = Some((version, text));
            }
            written
        } else {
            text
        };
        let synced = Synced {
            text,
            form,
            stat: saved.stat,
            hash: Some(saved.hash),
        };
        sync::save_ended(cx, buffer, Some(synced));
        if let Some(sync) = sync::sync_mut(cx.editor(), buffer) {
            sync.draft_source = draft_source;
        }
        if rebound {
            crate::mode::activate::saved_as(cx, buffer, &path);
        }
        if cx.editor().buffers.get(buffer).is_some_and(|b| !b.unsaved_file()) {
            super::recover::release(cx, buffer);
        }
        let version = saved_version.unwrap_or(version);
        let ed = cx.editor();
        note_batch_save(ed, buffer, version);
        if let Some(serial) = edit_session {
            crate::edit_session::saved(ed, buffer, serial, version, saved.hash);
        }
        ed.queue_event(EventKind::BufferSaved, Some(buffer), Vec::new());
        let echo: Arc<str> = format!("Wrote {}", shown(&path)).into();
        ed.message_literal(Arc::clone(&echo));
        if let Some(OnFileSaved(saved)) = ed.ext.get::<OnFileSaved>().copied() {
            saved(cx, &path);
        }
        if elevated && open {
            privileged::mark(cx, buffer)?;
        }
        Ok::<_, CmdError>((version, echo))
    })??;
    Ok(Receipt {
        path,
        version,
        bytes: write.bytes.len(),
        stat,
        echo: Some(echo),
    })
}

pub(super) enum WriteError {
    NotExpected,
    Failed(CmdError),
}

impl From<CmdError> for WriteError {
    fn from(err: CmdError) -> Self {
        Self::Failed(err)
    }
}

impl WriteError {
    pub(super) fn of(path: &Path, err: &io::Error) -> Self {
        if not_as_expected(err) {
            return Self::NotExpected;
        }
        let reason = Astray::of(err).map_or_else(
            || io_reason(err),
            |astray| astray.describe(|path| shown(path).to_string()),
        );
        let message = format!("Could not save {}: {reason}", shown(path));
        Self::Failed(CmdError::failed(ErrorKind::of_io(err), &message))
    }
}

/// The flag tells `write_and_end` whether to mark the buffer privileged.
async fn write_plain(
    core: &AsyncCx,
    write: &Write,
    cancel: &CancelToken,
) -> Result<(Written, bool), WriteError> {
    let path = &write.path;
    let err = match core
        .services()
        .vfs
        .save(path, write.bytes.clone(), &write.request)
        .await
    {
        Ok(saved) => return Ok((saved.into(), false)),
        Err(err) => err,
    };
    // Local elevation cannot grant access on a remote host.
    if is_refusal(&err) && !is_remote(path) {
        if !root_can_write(core, path, cancel).await? {
            // Windows' read-only attribute refuses the administrators too: a UAC prompt could not help.
            let message = format!(
                "Could not save {}: the file is read-only (its read-only attribute)",
                shown(path)
            );
            return Err(CmdError::failed(ErrorKind::of_io(&err), &message).into());
        }
        if root_wanted(core, path, write.asker.clone()).await? {
            // A refused password or an aborted prompt leaves the buffer's privileges unchanged.
            let written = write_as_root(
                core,
                path,
                write.buffer,
                write.bytes.clone(),
                &write.request,
                cancel,
            )
            .await?;
            return Ok((written, true));
        }
    }
    Err(WriteError::of(path, &err))
}

#[expect(clippy::disallowed_methods, reason = "looks at the file on the I/O pool")]
async fn root_can_write(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<bool, CmdError> {
    let _interrupt = core.keep_interruptible(cancel);
    let path = path.to_path_buf();
    privileged::prepare(core, cancel, move || Ok(elevation_helps(&path))).await
}

fn prompt_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| shown(path).to_string(), |n| n.to_string_lossy().into_owned())
}

async fn root_wanted(core: &AsyncCx, path: &Path, asker: Option<Asker>) -> Result<bool, CmdError> {
    let Some(asker) = asker else {
        return Ok(false);
    };
    let name = prompt_name(path);
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(format!("File {name} is not writable; save it as {}?", SUPERUSER)),
    };
    Ok(matches!(
        ask(core, asker, &spec, None).await?,
        ArgValue::Bool(true)
    ))
}

/// Nested batches defer the project check until the last guard drops.
#[derive(Debug)]
pub struct SaveBatch(Rc<Cell<usize>>);

#[derive(Default)]
struct OpenSaveBatches {
    open: Rc<Cell<usize>>,
    /// Record saves as they complete. `buffer.saved` can arrive after the batch ends.
    saved: Vec<(BufferId, Version)>,
    index: FxHashMap<BufferId, usize>,
}

pub fn save_batch(ed: &mut Editor) -> SaveBatch {
    let open = Rc::clone(&ed.ext.get_or_default::<OpenSaveBatches>().open);
    open.set(open.get() + 1);
    SaveBatch(open)
}

pub fn save_batch_open(ed: &Editor) -> bool {
    ed.ext
        .get::<OpenSaveBatches>()
        .is_some_and(|batches| batches.open.get() > 0)
}

fn note_batch_save(ed: &mut Editor, buffer: BufferId, version: Version) {
    if !save_batch_open(ed) {
        return;
    }
    let batches = ed.ext.get_or_default::<OpenSaveBatches>();
    if let Some(entry) = batches.index.get(&buffer).and_then(|&i| batches.saved.get_mut(i)) {
        entry.1 = version;
    } else {
        batches.index.insert(buffer, batches.saved.len());
        batches.saved.push((buffer, version));
    }
}

pub fn held_for_batch(ed: &Editor, buffer: BufferId) -> bool {
    ed.ext
        .get::<OpenSaveBatches>()
        .is_some_and(|batches| batches.index.contains_key(&buffer))
}

/// After the last batch closes, return each live buffer's latest version in first-save order.
pub fn take_batch_saves(ed: &mut Editor) -> Vec<(BufferId, Version)> {
    if save_batch_open(ed) {
        return Vec::new();
    }
    let Some(batches) = ed.ext.get_mut::<OpenSaveBatches>() else {
        return Vec::new();
    };
    batches.index.clear();
    let saved = std::mem::take(&mut batches.saved);
    saved
        .into_iter()
        .filter(|(b, _)| ed.buffers.get(*b).is_some())
        .collect()
}

impl Drop for SaveBatch {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

/// Returns the number of successful saves, or `None` when no file buffer was modified.
pub async fn save_some(core: &AsyncCx, asker: Asker, ask: bool) -> Result<Option<usize>, CmdError> {
    let modified: Vec<(BufferId, PathBuf)> = core.read(|r| {
        r.editor()
            .buffers
            .iter()
            .filter(|(_, b)| b.unsaved_text())
            .map(|(id, b)| {
                (
                    id,
                    b.file
                        .as_ref()
                        .map_or_else(|| PathBuf::from(b.name().as_ref()), |f| f.path.clone()),
                )
            })
            .collect()
    })?;
    if modified.is_empty() {
        return Ok(None);
    }
    let _batch = core.update(|cx| save_batch(cx.editor()))?;
    let mut all = !ask;
    let mut saved = 0;
    for (b, path) in modified {
        let choice = if all {
            choice::YES
        } else {
            save_question(core, &asker, &path).await?
        };
        match choice {
            choice::STOP => break,
            choice::NO => continue,
            choice::ALL => all = true,
            _ => {}
        }
        // A staging draft can disappear while the question is open when Git accepts its text.
        if core.read(|r| r.editor().buffers.get(b).is_some())? {
            save(core, b, &asker.cancel).await?;
            saved += 1;
        }
        if choice == choice::LAST {
            break;
        }
    }
    Ok(Some(saved))
}

async fn save_question(core: &AsyncCx, asker: &Asker, path: &Path) -> Result<&'static str, CmdError> {
    let label = format!("Save file {}? ", ned_platform::path::shown(path));
    let keys = format!(
        "(\\[{}], \\[{}], \\[{}], \\[{}], \\[{}]) ",
        choice::YES,
        choice::NO,
        choice::ALL,
        choice::LAST,
        choice::STOP
    );
    loop {
        if let KeyAnswer::Answer(answer) =
            read_choice(core, asker.clone(), QUESTION_MAP, &label, &keys).await?
        {
            let known = [choice::YES, choice::NO, choice::ALL, choice::LAST, choice::STOP];
            if let Some(answer) = known.into_iter().find(|known| **known == *answer) {
                return Ok(answer);
            }
        }
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread creates and inspects its private file fixtures"
)]
mod tests {
    use super::*;

    #[test]
    fn writing_to_a_volume_directory_appends_the_file_name() {
        if !ned_platform::RUNNING_ON_WINDOWS {
            return;
        }
        visit::tests::with_file("volume-write", async |t, b, file, _| {
            let dir = Path::new(r"\\?\Volume{00000000-0000-0000-0000-000000000001}\dir\");
            let path = t.read(|ed| resolve_write_path(ed.buffers.get(b).unwrap(), dir, Some(file)));
            assert_eq!(path, dir.join("file.txt"));
        });
    }

    #[test]
    fn a_link_to_the_confirmed_file_cannot_take_its_place_while_waiting() {
        visit::tests::with_file("save-entry", async |t, _, path, cancel| {
            let stat = t.core.services().vfs.lstat(path).await.unwrap();
            let mut request = request(&t.core, Expect::of(Some(&stat))).unwrap();
            request.expected_hash = Some(xxh3_128(b"saved\n"));
            request.no_follow = true;
            let held = write_turn(&t.core, path, Some(&stat), cancel).await.unwrap();
            let mut waiting = std::pin::pin!(write_turn(&t.core, path, Some(&stat), cancel));
            assert!(futures_util::poll!(&mut waiting).is_pending());
            let old = path.with_file_name("old");
            std::fs::rename(path, &old).unwrap();
            if !ned_platform::test_tools::symlink_or_skip(&old, path) {
                return;
            }
            drop(held);
            let turn = waiting.await.unwrap();
            let err = write_in_turn(&t.core, path, turn, Bytes::from_static(b"patch"), request)
                .await
                .unwrap_err();
            assert!(not_as_expected(&err), "{err}");
            assert_eq!(std::fs::read(old).unwrap(), b"saved\n");
        });
    }

    #[test]
    fn a_second_change_stops_the_file_edit() {
        visit::tests::with_file("file-edit-race", async |t, _, path, _| {
            let file = FileEdit::read(&t.core, path).await.unwrap();
            let result = file
                .apply(&t.core, |bytes| {
                    let other = match bytes {
                        b"saved\n" => "first",
                        b"first" => "second",
                        _ => panic!("unexpected read after the second change"),
                    };
                    std::fs::write(path, other).unwrap();
                    Ok((Some(Bytes::from_static(b"ours")), ()))
                })
                .await;
            assert!(result.is_err());
            assert_eq!(std::fs::read_to_string(path).unwrap(), "second");
        });
    }

    #[test]
    fn a_watch_report_allows_another_root_save_only_with_matching_metadata() {
        use ned_platform::test_tools::{set_mode, unix_only};
        use ned_platform::watch::{ChangeKind, FsBatch, FsChange};

        if !unix_only("Only the helper can read a file with mode 000") {
            return;
        }
        visit::tests::with_file("save-root-watch", async |t, b, path, cancel| {
            // The root helper saw the contents and left the file unreadable to us.
            set_mode(path, 0o000).unwrap();
            let stat = t.core.services().vfs.stat(path).await.unwrap();
            t.update(|cx| sync::sync_mut(cx.editor(), b).unwrap().stat = Some(stat));
            t.core.services().watch.inject(FsBatch {
                changes: vec![FsChange {
                    path: path.to_path_buf(),
                    kind: ChangeKind::Modified,
                }],
                rescan: false,
            });
            let target = || visited_target(&t.core, b, path, None, cancel);
            assert!(target().await.is_err());
            t.update(|cx| privileged::mark(cx, b).unwrap());
            let request = target().await.unwrap().checked(&t.core, cancel).await.unwrap();
            assert_eq!(request.expected_hash, Some(xxh3_128(b"saved\n")));
            set_mode(path, 0o200).unwrap();
            assert!(target().await.is_err());
        });
    }

    #[test]
    fn checking_whether_root_can_write_waits_for_io_and_hears_quit() {
        visit::tests::with_file("save-elevation", async |t, _, path, cancel| {
            let _held = t.hold(Prio::Io);
            let mut check = std::pin::pin!(root_can_write(&t.core, path, cancel));
            assert!(futures_util::poll!(check.as_mut()).is_pending());
            cancel.cancel();
            assert!(matches!(
                futures_util::poll!(check.as_mut()),
                std::task::Poll::Ready(Err(CmdError::Cancelled))
            ));
        });
    }

    #[test]
    fn a_batch_keeps_the_saves_it_held_after_it_ends_until_they_are_taken() {
        visit::tests::with_file("save-batch", async |t, b, _, cancel| {
            let batch = t.update(|cx| save_batch(cx.editor()));
            t.update(|cx| cx.edit(b).unwrap().insert(0, "x").unwrap());
            save(&t.core, b, cancel).await.unwrap();
            drop(batch);
            let version = t.read(|ed| ed.buffers.get(b).unwrap().version());
            assert!(
                t.read(|ed| held_for_batch(ed, b)),
                "still the batch's when it ended first"
            );
            assert_eq!(t.update(|cx| take_batch_saves(cx.editor())), [(b, version)]);
            assert!(!t.read(|ed| held_for_batch(ed, b)));
            assert!(t.update(|cx| take_batch_saves(cx.editor())).is_empty());
            let batch = t.update(|cx| save_batch(cx.editor()));
            t.update(|cx| cx.edit(b).unwrap().insert(0, "y").unwrap());
            save(&t.core, b, cancel).await.unwrap();
            drop(batch);
            t.update(|cx| cx.editor().kill_buffer(b));
            assert!(t.update(|cx| take_batch_saves(cx.editor())).is_empty());
        });
    }

    #[test]
    fn a_hex_source_must_still_be_writable_and_a_deleted_file_is_not_new() {
        visit::tests::with_file("hex-source", async |t, b, path, cancel| {
            t.update(|cx| cx.edit(b).unwrap().insert(0, "mine ").unwrap());
            let source = t.read(|ed| HexSource::of(ed.buffers.get(b).unwrap())).unwrap();
            let eligible = || t.update(|cx| source.current(cx.editor()).is_some());
            assert!(eligible());
            let saving = save_turn(&t.core, b, cancel).await.unwrap();
            assert!(!eligible());
            drop(saving);
            t.update(|cx| {
                cx.editor()
                    .buffers
                    .get_mut(b)
                    .unwrap()
                    .flags
                    .insert(BufferFlags::READ_ONLY)
            });
            assert!(!eligible());
            t.update(|cx| {
                cx.editor()
                    .buffers
                    .get_mut(b)
                    .unwrap()
                    .flags
                    .remove(BufferFlags::READ_ONLY)
            });
            assert!(eligible());
            std::fs::remove_file(path).unwrap();
            assert_eq!(sync::check(&t.core, b).await.unwrap(), Checked::Deleted);
            assert!(!eligible());
            assert!(t.read(|ed| HexSource::of(ed.buffers.get(b).unwrap()).is_none()));
        });
    }

    #[test]
    fn saving_a_revision_checks_the_last_decode_even_if_the_text_is_identical() {
        use crate::buffer::{BufferKind, BufferSpec, kind};
        use crate::compare::base::set_raw;

        let spec = BufferSpec::new("file @ HEAD", BufferKind::Special)
            .tool(kind::GIT)
            .with_text(Text::from("\u{fffd}"))
            .with_flags(BufferFlags::READ_ONLY);
        let mut b = Buffer::new(BufferId::default(), 0, Arc::clone(&spec.name), spec);
        set_raw(&mut b, true);
        assert!(check_encoding(&b).is_err());
        set_raw(&mut b, false);
        assert!(check_encoding(&b).is_ok());
    }

    #[test]
    fn save_as_to_the_same_path_never_writes_display_escapes_over_new_bytes() {
        visit::tests::with_file("save-raw", async |t, b, path, cancel| {
            std::fs::write(path, [0xff, 0x80]).unwrap();
            let asker = t.read(|ed| Asker::focused(ed, cancel.clone())).unwrap();
            let destination = write_path(&t.core, b, asker, path.to_owned()).unwrap();
            assert!(save_as(&t.core, b, destination, cancel).await.is_err());
            assert_eq!(std::fs::read(path).unwrap(), [0xff, 0x80]);
        });
    }
}
