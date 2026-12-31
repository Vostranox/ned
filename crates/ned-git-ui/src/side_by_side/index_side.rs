// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only a visible staging comparison can start a write. Edits during a write share the
//! next one. Keep unconfirmed text in a draft until Git stores it and discard the draft
//! only if it is untouched.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, ModeId, Prio, Version};
use ned_core::buffer::lifecycle::{KeepUnsaved, keep_unsaved, unsaved_copy};
use ned_core::buffer::{Buffer, BufferFlags, BufferKind, BufferSpec};
use ned_core::compare::base::{self, Base};
use ned_core::compare::{self, model};
use ned_core::edit::commit::commit_buffer;
use ned_core::files::encoding::{FileForm, decode_again, encode, raw_view, verbatim_meta};
use ned_core::files::sync::FileSync;
use ned_core::mode::activate;
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor, TaskScope};
use ned_git::blobs::{BlobCache, Entry, matches_blob};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::{RepoHandle, WriteOp};
use ned_text::{Eol, HistoryPolicy, Text, TextMeta};
use tokio_util::bytes::Bytes;

use super::sides::{self, Side};
use crate::revision::{self, VisitOrder};
use crate::{gutter_ui, process_buffer, sections};

/// Keep the buffer modified until Git confirms it holds the current text.
#[derive(Debug)]
struct IndexSide {
    repo: RepoHandle,
    path: RepoPath,
    original: Original,
    /// The last edit made in the staging comparison, shared with the running write.
    writing: Option<Rc<RefCell<Text>>>,
}

/// The index entry and checkout that supplied the text. Only a lossless checkout has a writer.
#[derive(Clone, Debug)]
struct Original {
    entry: Entry,
    text: Text,
    meta: Option<TextMeta>,
    /// Only the checkout tells us which LFs stand for CRs. Edits can add either character.
    write_eol: Eol,
}

/// A write can still need this copy after the index buffer closes.
#[derive(Debug)]
struct NotStaged {
    side: BufferId,
    file: PathBuf,
    of: Version,
    spec: BufferSpec,
    entry: Entry,
    mode: ModeId,
    writing: bool,
    reopened: Option<BufferId>,
}

/// The copy can become an ordinary document before its creation event runs.
struct CopyMode(ModeId);

#[derive(Debug)]
struct Write {
    comparison: u64,
    repo: RepoHandle,
    path: RepoPath,
    version: Version,
    text: Text,
    latest: Rc<RefCell<Text>>,
}

/// Only a single regular file at stage zero can be edited as text.
async fn entry(repo: &RepoHandle, path: &RepoPath, cancel: &CancelToken) -> Result<Option<Entry>, CmdError> {
    let entries = repo
        .index_entries(std::slice::from_ref(path), cancel.clone())
        .await
        .map_err(sections::git_error)?;
    let Some([item]) = entries.get(path).map(Vec::as_slice) else {
        return Ok(None);
    };
    sides::refuse_link(path, item.mode)?;
    Ok(
        (item.stage == 0 && matches!(item.mode, 0o100644 | 0o100755)).then(|| Entry {
            mode: item.mode,
            oid: Arc::from(item.oid.as_str()),
        }),
    )
}

async fn read(
    core: &AsyncCx,
    repo: &RepoHandle,
    path: &RepoPath,
    form: FileForm,
    cancel: &CancelToken,
) -> Result<Original, CmdError> {
    let file = sides::readable(repo, path)?;
    let missing = || CmdError::UserLiteral(format!("{} is not in the index", path.heading()).into());
    let entry = entry(repo, path, cancel).await?.ok_or_else(missing)?;
    // The checkout must see the current filter configuration, even after a previous visit.
    let bytes = BlobCache::new(repo.clone())
        .interactive()
        .checked_out(&entry.oid, &file, cancel.clone())
        .await
        .map_err(|err| revision::read_error(err, revision::INDEX, path))?
        .ok_or_else(missing)?;
    let (text, meta, write_eol, bytes) = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            let (text, meta, write_eol) = match decode_again(&bytes, form) {
                Ok((text, meta)) => {
                    let writer = verbatim_meta(&text, meta);
                    let exact = !text.chunks(0..text.len()).any(|chunk| chunk.contains('\0'))
                        && encode(&text, &writer).is_ok_and(|written| written == bytes);
                    (text, exact.then_some(meta), writer.eol)
                }
                Err(_) => (raw_view(&bytes), None, Eol::Lf),
            };
            (text, meta, write_eol, bytes)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?;
    // A checkout filter can drop text even when every displayed character round-trips.
    let meta = if meta.is_some()
        && gutter_ui::hash_object(repo, Some(path), bytes, false, cancel.clone()).await? == entry.oid
    {
        meta
    } else {
        None
    };
    Ok(Original {
        entry,
        text,
        meta,
        write_eol,
    })
}

/// Only this private buffer may stage edits. Other views of the index stay read-only.
pub(super) async fn open(
    core: &AsyncCx,
    order: VisitOrder,
    repo: &RepoHandle,
    path: &RepoPath,
    file: BufferId,
) -> Result<Side, CmdError> {
    let cannot_stage =
        || CmdError::UserLiteral(format!("{} cannot be staged without losing text", path.heading()).into());
    let form = core
        .read(|r| {
            let buffer = r.editor().buffers.get(file)?;
            (!buffer.is_hex() && !buffer.ext.get::<FileSync>().is_some_and(FileSync::is_raw))
                .then(|| buffer.form())
        })?
        .ok_or_else(cannot_stage)?;
    let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
    let original = read(core, repo, path, form, &quit).await?;
    core.update(|cx| {
        quit.check()?;
        if cx.editor().buffers.get(file).is_none_or(|b| b.form() != form) {
            return Err(CmdError::Cancelled);
        }
        let side = sides::private_side(cx, order, repo, revision::INDEX, path, original.text.clone())?;
        let buffer = cx
            .editor()
            .buffers
            .get_mut(side.buffer)
            .ok_or(CmdError::Cancelled)?;
        buffer.flags.remove(BufferFlags::READ_ONLY);
        buffer.set_history_policy(HistoryPolicy::Record);
        base::read_as(buffer, original.meta);
        buffer.ext.insert(IndexSide {
            repo: repo.clone(),
            path: path.clone(),
            original,
            writing: None,
        });
        buffer.ext.insert(base::Reader(reread));
        buffer.ext.insert(KeepUnsaved(keep));
        Ok(side)
    })?
}

fn reread(core: AsyncCx, b: BufferId, form: FileForm, cancel: CancelToken) -> base::ReadFuture {
    Box::pin(async move {
        let (repo, path) = core
            .read(|r| {
                let side = r.editor().buffers.get(b)?.ext.get::<IndexSide>()?;
                Some((side.repo.clone(), side.path.clone()))
            })?
            .ok_or(CmdError::Cancelled)?;
        let original = read(&core, &repo, &path, form, &cancel).await?;
        Ok(base::Reading {
            text: original.text.clone(),
            accept: Box::new(move |buffer| {
                base::read_as(buffer, original.meta);
                if let Some(side) = buffer.ext.get_mut::<IndexSide>() {
                    side.original = original;
                }
            }),
        })
    })
}

/// A window can switch buffers before the next command ends the comparison.
fn staging_comparison(ed: &Editor, b: BufferId) -> Option<u64> {
    let (c, side) = compare::of_buffer(ed, b)?;
    (side == model::Side::A
        && matches!(c.base, Base::Index)
        && c.still_bound(ed)
        && compare::session::still_shown(ed, c))
    .then_some(c.id)
}

pub(super) fn on_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get(b) else {
        return Ok(Value::Nil);
    };
    let Some(side) = buffer.ext.get::<IndexSide>() else {
        return Ok(Value::Nil);
    };
    if let Some(latest) = &side.writing {
        if staging_comparison(ed, b).is_some() {
            *latest.borrow_mut() = buffer.text().clone();
        }
        return Ok(Value::Nil);
    }
    if let Some(first) = next_write(cx, b) {
        cx.spawn(TaskScope::Detached, "git-compare-stage", move |core| {
            Box::pin(async move {
                let mut next = Some(first);
                while let Some(write) = next {
                    let written = stage(&core, b, &write).await;
                    next = core
                        .update(|cx| write_ended(cx, b, &write, written))
                        .ok()
                        .flatten();
                }
            })
        });
    }
    Ok(Value::Nil)
}

/// Forget the old saved version so undoing back to it queues a write too.
fn next_write(cx: &mut Cx<'_>, b: BufferId) -> Option<Write> {
    commit_buffer(cx, b);
    let ed = cx.editor();
    let comparison = staging_comparison(ed, b)?;
    let buffer = ed.buffers.get_mut(b).filter(|buffer| buffer.modified())?;
    buffer.ext.get::<IndexSide>()?.original.meta?;
    buffer.forget_saved();
    let (version, text) = (buffer.version(), buffer.text().clone());
    let side = buffer.ext.get_mut::<IndexSide>()?;
    let latest = Rc::new(RefCell::new(text.clone()));
    side.writing = Some(Rc::clone(&latest));
    Some(Write {
        latest,
        comparison,
        repo: side.repo.clone(),
        path: side.path.clone(),
        version,
        text,
    })
}

/// A stale edit must be kept separately before the comparison can follow the new entry.
enum Outcome {
    Stored(Original),
    Moved(CmdError),
}

/// A comparison that ended while waiting cannot write. Only its own previous write can advance
/// the entry it expects while it waits.
async fn stage(core: &AsyncCx, b: BufferId, write: &Write) -> Result<Outcome, CmdError> {
    let Write { repo, path, text, .. } = write;
    let cancel = CancelToken::detached();
    let turn =
        process_buffer::index_turn(core, &repo.paths().git_dir, std::slice::from_ref(path), &cancel).await?;
    let original = core
        .read(|r| {
            let ed = r.editor();
            if staging_comparison(ed, b) != Some(write.comparison) {
                return None;
            }
            Some(ed.buffers.get(b)?.ext.get::<IndexSide>()?.original.clone())
        })?
        .ok_or(CmdError::Cancelled)?;
    let meta = TextMeta {
        eol: original.write_eol,
        ..original.meta.ok_or(CmdError::Cancelled)?
    };
    let edited = text.clone();
    let contents = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| encode(&edited, &meta))
        .await
        .map_err(|_| CmdError::Cancelled)?
        .map_err(|err| CmdError::UserLiteral(format!("{} in the index: {err}", path.heading()).into()))?;
    if core.read(|r| staging_comparison(r.editor(), b))? != Some(write.comparison) {
        return Err(CmdError::Cancelled);
    }
    let result = gutter_ui::stage_contents(
        core,
        repo,
        path,
        original.entry.clone(),
        contents.clone(),
        cancel.clone(),
        &turn,
    )
    .await;
    let oid = match result {
        Ok(oid) => oid,
        Err(err) => {
            if !matches!(err, CmdError::Cancelled | CmdError::Stopped(_))
                && let Ok(now) = entry(repo, path, &cancel).await
                && now.as_ref() != Some(&original.entry)
            {
                return Ok(Outcome::Moved(err));
            }
            return Err(err);
        }
    };
    let stored = Entry {
        mode: original.entry.mode,
        oid,
    };
    let verified = verify_stored(repo, path, &stored.oid, contents).await;
    // An undo can outlive the comparison. Restore only our own write, in the same turn.
    // Other unsent edits of a closed comparison stay in its draft.
    let undone = *write.latest.borrow() == original.text;
    if undone {
        if stored != original.entry {
            let restore = WriteOp::replacing_entry(path, stored, Some(&original.entry.oid));
            process_buffer::run_with_turn(core, repo, process_buffer::GitRun::Write(restore), Some(turn))
                .await?;
        }
        return Ok(Outcome::Stored(original));
    }
    verified?;
    Ok(Outcome::Stored(Original {
        entry: stored,
        text: text.clone(),
        ..original
    }))
}

async fn verify_stored(repo: &RepoHandle, path: &RepoPath, oid: &str, contents: Bytes) -> CmdResult {
    // Git may store CRLF as LF. No other change to the submitted bytes is safe to discard.
    if matches_blob(repo, oid, contents.clone())
        .await
        .map_err(sections::git_error)?
    {
        return Ok(());
    }
    if contents.contains(&b'\r')
        && matches_blob(repo, oid, Bytes::from(with_lf(&contents)))
            .await
            .map_err(sections::git_error)?
    {
        return Ok(());
    }
    Err(CmdError::user(format!(
        "A Git filter changed {} on the way into the index",
        path.label()
    )))
}

fn with_lf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for (at, &byte) in bytes.iter().enumerate() {
        if byte != b'\r' || bytes.get(at + 1) != Some(&b'\n') {
            out.push(byte);
        }
    }
    out
}

fn write_ended(
    cx: &mut Cx<'_>,
    b: BufferId,
    write: &Write,
    written: Result<Outcome, CmdError>,
) -> Option<Write> {
    commit_buffer(cx, b);
    let ed = cx.editor();
    let open = ed
        .buffers
        .get_mut(b)
        .and_then(|buffer| buffer.ext.get_mut::<IndexSide>()?.writing.take())
        .is_some();
    let moved = matches!(written, Ok(Outcome::Moved(_)));
    match written {
        Ok(Outcome::Stored(stored)) if open => {
            let buffer = ed.buffers.get_mut(b)?;
            let staged = buffer.version() == write.version || buffer.text() == &stored.text;
            buffer.ext.get_mut::<IndexSide>()?.original = stored;
            if staged {
                buffer.set_unmodified();
                if let Some(copy) = copy_of(ed, b) {
                    drop_copy(ed, copy);
                }
                return None;
            }
            next_write(cx, b)
        }
        Ok(Outcome::Stored(stored)) => {
            let copy = copy_of(ed, b)?;
            let kept = ed.buffers.get(copy)?.ext.get::<NotStaged>()?;
            let different = kept.spec.text != stored.text;
            let reopened = kept.reopened;
            let previous = kept.entry.clone();
            // Only a queued edit of the same entry can follow this write.
            if let Some(newer) = reopened
                && let Some(side) = ed
                    .buffers
                    .get_mut(newer)
                    .and_then(|buffer| buffer.ext.get_mut::<IndexSide>())
                && side.writing.is_some()
                && side.original.entry == previous
                && side.original.meta == stored.meta
            {
                side.original = stored;
            }
            if different {
                release(ed, copy, None);
            } else if reopened.is_some() {
                leave_copy(ed, copy);
            } else {
                drop_copy(ed, copy);
            }
            None
        }
        Ok(Outcome::Moved(err)) | Err(err) => {
            // The user may have typed more while Git was writing.
            keep_unsaved(ed, b);
            let why = (!matches!(err, CmdError::Cancelled)).then_some(&err);
            match copy_of(ed, b) {
                Some(copy) if open && !moved => say_kept(ed, copy, why),
                Some(copy) => {
                    release(ed, copy, why);
                    if let Some(id) = staging_comparison(ed, b) {
                        ed.buffers.get_mut(b)?.set_unmodified();
                        compare::session::reread_base(cx, id);
                    }
                }
                None if why.is_some() => ed.message(err.to_string()),
                None => {}
            }
            None
        }
    }
}

/// An edited or saved copy belongs to the user. Keep the side's text in a fresh document.
fn keep(ed: &mut Editor, b: BufferId) {
    let Some(buffer) = ed.buffers.get(b).filter(|buffer| buffer.modified()) else {
        return;
    };
    let Some(side) = buffer.ext.get::<IndexSide>() else {
        return;
    };
    let marker = NotStaged {
        side: b,
        file: side.path.under(&side.repo.paths().worktree),
        of: buffer.version(),
        spec: BufferSpec::new(&format!("{} (not staged)", side.path.label()), BufferKind::File)
            .in_dir(buffer.dir.clone())
            .with_text(buffer.text().clone()),
        entry: side.original.entry.clone(),
        mode: buffer.major,
        writing: side.writing.is_some(),
        reopened: None,
    };
    if let Some(old) = copy_of(ed, b) {
        ed.flush(old);
        if let Some(copy) = ed.buffers.get_mut(old)
            && holds(copy, &marker.spec.text)
            && let Some(kept) = copy.ext.get_mut::<NotStaged>()
            && kept.of == marker.of
        {
            kept.writing = marker.writing;
            return;
        }
        drop_copy(ed, old);
    }
    track_copy(ed, marker);
}

fn holds(copy: &Buffer, text: &Text) -> bool {
    copy.untouched_copy() && copy.text() == text
}

fn track_copy(ed: &mut Editor, marker: NotStaged) {
    let copy = make_copy(ed, &marker);
    if let Some(buffer) = ed.buffers.get_mut(copy) {
        buffer.ext.insert(marker);
        buffer.ext.insert(KeepUnsaved(keep_pending));
    }
}

/// The side can be gone and its copy edited or saved when ned asks about leaving.
fn keep_pending(ed: &mut Editor, copy: BufferId) {
    let Some(buffer) = ed.buffers.get(copy) else {
        return;
    };
    let Some(kept) = buffer.ext.get::<NotStaged>() else {
        return;
    };
    if ed.buffers.get(kept.side).is_some() || holds(buffer, &kept.spec.text) {
        return;
    }
    if let Some((kept, _)) = detach(ed, copy) {
        track_copy(ed, kept);
    }
}

fn make_copy(ed: &mut Editor, kept: &NotStaged) -> BufferId {
    let copy = unsaved_copy(ed, kept.side, kept.of, kept.spec.clone());
    if let Some(buffer) = ed.buffers.get_mut(copy) {
        buffer.ext.insert(CopyMode(kept.mode));
    }
    copy
}

fn copy_of(ed: &Editor, b: BufferId) -> Option<BufferId> {
    ed.buffers
        .iter()
        .find(|(_, buffer)| buffer.ext.get::<NotStaged>().is_some_and(|kept| kept.side == b))
        .map(|(copy, _)| copy)
}

/// Detach the copy. The caller can discard it only if nobody has taken it up.
fn detach(ed: &mut Editor, copy: BufferId) -> Option<(NotStaged, bool)> {
    ed.flush(copy);
    let buffer = ed.buffers.get_mut(copy)?;
    let kept = buffer.ext.remove::<NotStaged>()?;
    buffer.ext.remove::<KeepUnsaved>();
    let untouched = holds(buffer, &kept.spec.text);
    Some((kept, untouched))
}

fn drop_copy(ed: &mut Editor, copy: BufferId) {
    if let Some((_, true)) = detach(ed, copy)
        && ed.view_showing(copy).is_none()
    {
        ed.kill_buffer(copy);
    }
}

fn say_kept(ed: &mut Editor, copy: BufferId, err: Option<&CmdError>) {
    let Some(name) = ed.buffers.get(copy).map(|buffer| buffer.name().clone()) else {
        return;
    };
    let why = err.map(|err| format!(". {err}")).unwrap_or_default();
    ed.message_literal(format!("Not staged: your text is in {name}{why}"));
}

/// The side is gone. If the user took the copy while Git ran, the snapshot is all we have.
fn leave_copy(ed: &mut Editor, copy: BufferId) -> Option<BufferId> {
    let (kept, untouched) = detach(ed, copy)?;
    Some(if untouched { copy } else { make_copy(ed, &kept) })
}

fn release(ed: &mut Editor, copy: BufferId, err: Option<&CmdError>) {
    if let Some(copy) = leave_copy(ed, copy) {
        say_kept(ed, copy, err);
    }
}

/// A new staging comparison can queue an edit behind an earlier write to the same file.
/// Keep the earlier draft and let that write tell the new side which entry it stored.
pub(super) fn reopened(ed: &mut Editor, b: BufferId) {
    let side = ed.buffers.get(b).and_then(|buffer| buffer.ext.get::<IndexSide>());
    let Some(file) = side.map(|side| side.path.under(&side.repo.paths().worktree)) else {
        return;
    };
    let earlier: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, buffer)| {
            buffer
                .ext
                .get::<NotStaged>()
                .is_some_and(|kept| kept.file == file && kept.side != b)
        })
        .map(|(copy, _)| copy)
        .collect();
    for copy in earlier {
        if let Some(kept) = ed
            .buffers
            .get_mut(copy)
            .and_then(|b| b.ext.get_mut::<NotStaged>())
        {
            kept.reopened = Some(b);
        }
    }
}

/// Let a pending write finish before telling the user where the draft went.
pub(super) fn on_killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(copy) = args
        .first()
        .and_then(Value::as_buffer)
        .and_then(|b| copy_of(ed, b))
        && let Some(kept) = ed
            .buffers
            .get(copy)
            .and_then(|buffer| buffer.ext.get::<NotStaged>())
        && !kept.writing
    {
        release(ed, copy, None);
    }
    Ok(Value::Nil)
}

pub(super) fn on_copy_created(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(copy) = args.first().and_then(Value::as_buffer)
        && let Some(CopyMode(mode)) = cx.editor().buffers.get_mut(copy).and_then(|b| b.ext.remove())
    {
        activate::set_major(cx, copy, mode).map_err(|err| CmdError::user(err.to_string()))?;
    }
    Ok(Value::Nil)
}
