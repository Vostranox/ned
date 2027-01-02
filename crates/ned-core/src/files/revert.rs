// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Revert uses one undoable diff so cursors and marks stay put in unchanged text.
//! Raw views stay raw unless reopened with an explicit encoding.

use std::io;
use std::path::{Path, PathBuf};

use encoding_rs::Encoding;
use ned_base::{BufferId, CancelToken, Cancelled, ErrorKind, Prio, Version, defer_drop};
use ned_platform::fs::{FileKind, Stat};
use ned_text::Text;
use xxhash_rust::xxh3::xxh3_128;

use super::diff::FileChange;
use super::encoding::{FileForm, decode_again, decode_in, raw_view};
use super::io_reason;
use super::marks;
use super::sync::{self, FileSync, Synced};
use super::visit::{MAX_TEXT_BYTES, shown};
use crate::Editor;
use crate::buffer::BufferFlags;
use crate::command::args::{ArgSpec, ArgValue, cancellable};
use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::edit::open_tx::Origin;
use crate::event::kinds::EventKind;
use crate::mode::activate;
use crate::prompt::{Asker, ask};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

/// Event arguments are the buffer and whether the reload was automatic.
pub const REVERTED: &str = "file.reverted";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RevertOpts {
    pub noconfirm: bool,
    pub preserve_modes: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reverted {
    Reverted,
    Declined,
}

/// Buffer state before the confirmation prompt and file read.
struct Seen {
    path: PathBuf,
    /// Distinguishes a deleted file from one never saved.
    existed: bool,
    privileged: bool,
    modified: bool,
    raw: bool,
    disk: FileForm,
    text: Text,
    version: Version,
    form: FileForm,
}

/// A watcher can report newer bytes during the read without changing the buffer version.
struct Before<'a> {
    path: &'a Path,
    version: Version,
    form: FileForm,
    observed: u64,
    generation: u64,
    reports: u64,
}

/// Text, file form, raw view flag, optional edit and hash of the original bytes.
type Fresh = (Text, FileForm, bool, Option<FileChange>, u128);

pub async fn revert(
    core: &AsyncCx,
    buffer: BufferId,
    opts: RevertOpts,
    cancel: &CancelToken,
) -> Result<Reverted, CmdError> {
    reread(core, buffer, opts, None, cancel).await
}

/// Listings without a file delegate refresh to their provider.
pub async fn revert_or_refresh(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    let listing = core.read(|r| {
        r.editor()
            .buffers
            .get(buffer)
            .is_some_and(|b| b.file.is_none() && b.provider.is_some())
    })?;
    if listing {
        return crate::list::provider::refresh(core, buffer, crate::buffer::Refresh::User).await;
    }
    revert(core, buffer, RevertOpts::default(), cancel)
        .await
        .map(drop)
}

/// Invalid bytes in the chosen encoding leave the buffer unchanged.
pub async fn reopen(
    core: &AsyncCx,
    buffer: BufferId,
    encoding: &'static Encoding,
    cancel: &CancelToken,
) -> Result<Reverted, CmdError> {
    reread(core, buffer, RevertOpts::default(), Some(encoding), cancel).await
}

pub(super) fn no_file() -> CmdError {
    CmdError::user("Buffer does not seem to be associated with any file")
}

async fn reread(
    core: &AsyncCx,
    buffer: BufferId,
    opts: RevertOpts,
    chosen: Option<&'static Encoding>,
    cancel: &CancelToken,
) -> Result<Reverted, CmdError> {
    let seen = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(buffer);
            let b = ed.buffers.get(buffer)?;
            if b.flags.contains(BufferFlags::LOADING) {
                return Some(Err(CmdError::user(format!("{} is still loading", b.name()))));
            }
            let sync = b.ext.get::<FileSync>();
            let file = b.file.as_ref()?;
            Some(Ok(Seen {
                path: file.path.clone(),
                privileged: super::privileged::is_privileged(ed, buffer),
                existed: file.stat.is_some(),
                modified: b.modified() || sync.is_some_and(|s| s.meta_changed),
                raw: sync.is_some_and(FileSync::is_raw),
                disk: sync.map_or(b.form(), |s| s.disk),
                text: b.text().clone(),
                version: b.version(),
                form: b.form(),
            }))
        })?
        .ok_or_else(no_file)??;
    if seen.modified && !opts.noconfirm && !confirmed(core, &seen, cancel).await? {
        return Ok(Reverted::Declined);
    }
    let _activity = crate::redisplay::modeline::RunningActivity::begin(
        core,
        "file.revert",
        format!("Reading {}", shown(&seen.path)),
    )?;
    let (observed, generation, reports) = core.read(|r| {
        sync::state(r.editor(), buffer).map_or((0, 0, 0), |sync| {
            (sync.observed, sync.generation, sync.report_count())
        })
    })?;
    let (stat, bytes, writable) = read(core, &seen, cancel).await?;
    let Seen {
        path,
        raw,
        disk,
        text: current,
        version,
        form: old_form,
        ..
    } = seen;
    let source = path.clone();
    let fresh = core
        .services()
        .cpu
        .run(
            Prio::Interactive,
            cancel.clone(),
            move |cancel| -> Result<Result<Fresh, CmdError>, Cancelled> {
                let hash = xxh3_128(&bytes);
                let decoded = match chosen {
                    Some(chosen) => match decode_in(&bytes, chosen) {
                        Ok(value) => Some(value),
                        Err(err) => {
                            return Ok(Err(CmdError::user(format!(
                                "{} is {err}; it stays as it was",
                                shown(&source)
                            ))));
                        }
                    },
                    None if raw => None,
                    // A BOM takes precedence over the previous encoding on a normal revert.
                    None => decode_again(&bytes, disk).ok(),
                };
                let (text, form, raw) = match decoded {
                    Some((text, meta)) => {
                        let form = if chosen.is_some() {
                            FileForm::reopened(&text, meta)
                        } else {
                            disk.reread(&text, meta)
                        };
                        (text, form, false)
                    }
                    None if !super::visit::raw_fits(bytes.len()) => {
                        return Ok(Err(super::visit::too_large(&source)));
                    }
                    None => (raw_view(&bytes), FileForm::default(), true),
                };
                let plan = if text == current {
                    None
                } else {
                    Some(FileChange::reload(&current, &text, version, cancel)?)
                };
                Ok(Ok((text, form, raw, plan, hash)))
            },
        )
        .await??;
    let (text, form, raw, plan, hash) = fresh?;
    let synced = Synced {
        text,
        form,
        stat,
        hash: Some(hash),
    };
    let keep_modes = opts.preserve_modes || raw;
    let before = Before {
        path: &path,
        version,
        form: old_form,
        observed,
        generation,
        reports,
    };
    core.update(|cx| {
        settle(cx, buffer, before, plan, synced, raw, keep_modes)?;
        if let Some(writable) = writable {
            marks::recheck(cx.editor(), buffer, writable, raw);
        }
        Ok::<_, CmdError>(())
    })??;
    Ok(Reverted::Reverted)
}

async fn confirmed(core: &AsyncCx, seen: &Seen, cancel: &CancelToken) -> Result<bool, CmdError> {
    let Some(asker) = Asker::for_task(core, cancel.clone())? else {
        return Ok(false);
    };
    let spec = ArgSpec::YesNo {
        prompt: format!(
            "Discard edits and reread from {}? ",
            ned_platform::path::shown(&seen.path)
        )
        .into(),
    };
    Ok(matches!(
        ask(core, asker, &spec, None).await?,
        ArgValue::Bool(true)
    ))
}

async fn read(
    core: &AsyncCx,
    seen: &Seen,
    cancel: &CancelToken,
) -> Result<(Option<Stat>, ned_platform::fs::Bytes, Option<bool>), CmdError> {
    let vfs = &core.services().vfs;
    let failed = |err: io::Error| match err.kind() {
        io::ErrorKind::NotFound if seen.existed => CmdError::user(format!(
            "File {} no longer exists!",
            ned_platform::path::shown(&seen.path)
        )),
        io::ErrorKind::NotFound => CmdError::user(format!(
            "Cannot revert nonexistent file {}",
            ned_platform::path::shown(&seen.path)
        )),
        _ => {
            let message = format!("Cannot read {}: {}", shown(&seen.path), io_reason(&err));
            CmdError::failed(ErrorKind::of_io(&err), &message)
        }
    };
    let stat = match cancellable(cancel, vfs.stat(&seen.path)).await? {
        Ok(stat) => Some(stat),
        Err(err) if seen.privileged && err.kind() == io::ErrorKind::PermissionDenied => None,
        Err(err) => return Err(failed(err)),
    };
    if stat.as_ref().is_some_and(|s| s.kind == FileKind::Other) {
        // A FIFO's read would block an I/O worker until a writer comes.
        let message = format!("Cannot read {}: not a regular file", shown(&seen.path));
        return Err(CmdError::failed(ErrorKind::InvalidArgument, &message));
    }
    let bytes = match cancellable(cancel, vfs.read_max(&seen.path, MAX_TEXT_BYTES - 1)).await? {
        Ok(bytes) => bytes,
        Err(err) if seen.privileged && err.kind() == io::ErrorKind::PermissionDenied => {
            super::privileged::read_as_root(core, &seen.path, cancel).await?
        }
        Err(err) => return Err(failed(err)),
    };
    let writable = if seen.privileged {
        None
    } else {
        cancellable(cancel, vfs.writable(&seen.path)).await?.ok()
    };
    Ok((stat, bytes, writable))
}

fn settle(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    before: Before<'_>,
    plan: Option<FileChange>,
    mut synced: Synced,
    raw: bool,
    keep_modes: bool,
) -> Result<(), CmdError> {
    let changed = || CmdError::user("The buffer changed while its file was read; revert again");
    if let Err(err) = cx.editor().may_change(buffer) {
        defer_drop((plan, synced.text));
        return Err(CmdError::user(err.to_string()));
    }
    let Some(b) = cx.editor().buffers.get(buffer) else {
        defer_drop((plan, synced.text));
        return Err(CmdError::user("No such buffer"));
    };
    // A save under another name can change the visited file without changing the text.
    if b.version() != before.version
        || b.form() != before.form
        || b.file.as_ref().is_none_or(|file| file.path != before.path)
        || b.open_tx().is_some_and(|tx| !tx.is_empty())
        || b.ext.get::<FileSync>().is_some_and(|sync| {
            sync.saving > 0
                || sync.generation != before.generation
                || ((sync.observed != before.observed || sync.report_count() != before.reports)
                    && !sync.verified(synced.stat.as_ref(), synced.hash))
        })
    {
        defer_drop((plan, synced.text));
        return Err(changed());
    }
    match plan {
        Some(plan) => {
            if let Err(err) = sync::apply(cx, buffer, plan, Origin::Disk) {
                defer_drop(synced.text);
                return Err(err.on_stale(changed));
            }
        }
        None => {
            if let Some(b) = cx.editor().buffers.get_mut(buffer) {
                if b.ext
                    .get::<FileSync>()
                    .and_then(|sync| sync.raw)
                    .is_some_and(|at| at != before.version)
                {
                    b.restart_history();
                }
                b.mark_saved(before.version);
            }
        }
    }
    // Share the buffer's rope with the sync base and drop the decoded copy off the core.
    if let Some(b) = cx.editor().buffers.get(buffer) {
        defer_drop(std::mem::replace(&mut synced.text, b.text().clone()));
    }
    if let Some(b) = cx.editor().buffers.get_mut(buffer) {
        let version = b.version();
        let was_raw = b
            .ext
            .get_mut::<FileSync>()
            .is_some_and(|sync| std::mem::replace(&mut sync.raw, raw.then_some(version)).is_some());
        b.form = synced.form;
        if raw {
            b.flags.insert(BufferFlags::READ_ONLY);
        } else if was_raw && !b.explicitly_read_only() {
            b.flags.remove(BufferFlags::READ_ONLY);
        }
    }
    sync::resynced(cx, buffer, synced);
    // Reactivating the major mode would unbind Finish and Cancel while the caller waits.
    if !keep_modes && crate::edit_session::waiting_program(cx.editor(), buffer).is_none() {
        activate::visited(cx, buffer);
    }
    notify(cx.editor(), buffer, false);
    Ok(())
}

pub(super) fn notify(ed: &mut Editor, buffer: BufferId, automatic: bool) {
    ed.queue_event(
        EventKind::Feature(REVERTED.into()),
        Some(buffer),
        vec![Value::Bool(automatic)],
    );
}

/// `ned-edit` registers `buffer.revert`.
pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
