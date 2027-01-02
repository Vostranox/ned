// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Recovery copies of unsaved documents when the server ends without asking about them.
//! A server started with `-Q` keeps, lists and restores none.
//! A restore may replace only the original text or what the user reviewed in the diff.
//! Keep a restored draft on disk until a save, confirmed close or clean shutdown.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Cancelled, CpuPool, Prio, Version, ViewId};
use ned_platform::fs::rescue_format::{self, MANIFEST, parse_manifest, stamp_time};
use ned_platform::fs::{Bytes, Stat};
use ned_text::{Eol, Text, TextMeta};
use xxhash_rust::xxh3::xxh3_128;

use super::conflict::unified;
use super::diff::FileChange;
use super::{context, encoding, revert, sync, visit};
use crate::buffer::{BufferFlags, BufferKind, BufferSpec};
use crate::command::args::{ArgSpec, ArgValue, Args, SourceSpec, cancellable};
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::edit::open_tx::{Caps, Origin};
use crate::editor::Editor;
use crate::event::kinds::EventKind;
use crate::mode::activate::set_major;
use crate::prompt::{Asker, ask};
use crate::registry::{RegisterError, Registrar};
use crate::view::display_rule::{DisplayAction, DisplayParams, display_unselected};
use crate::view::{ViewRole, ops, side};

pub use ned_platform::fs::rescue_format::{Copy, Disk, RECOVER as DIR};

/// Age counts from the first announcement.
pub const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

const DIFF_BUFFER: &str = "Recover";

#[derive(Clone, Debug)]
pub struct Pending {
    pub name: Arc<str>,
    pub file: Option<PathBuf>,
    pub text: Text,
    pub encoding: &'static str,
    pub bom: bool,
    pub eol: Eol,
    /// Encoding on disk before a pending change to the file format.
    pub was: Option<&'static str>,
    /// What the file held when the buffer was last in step with it.
    pub disk: Disk,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub dir: PathBuf,
    /// Directory name with a UTC timestamp and random suffix.
    pub stamp: String,
    pub copies: Vec<Copy>,
}

#[derive(Clone, Debug)]
struct Backup {
    dir: PathBuf,
    name: String,
    stat: Stat,
    hash: u128,
}

impl Backup {
    fn remove(&self) -> io::Result<()> {
        rescue_format::remove_known_copy(&self.dir, &self.name, &self.stat, self.hash)
    }
}

/// A second recovery can replace the same buffer before it is saved.
#[derive(Default)]
struct Restored(Vec<Backup>);

fn backups(ed: &Editor) -> Vec<Backup> {
    ed.buffers
        .iter()
        .filter_map(|(_, b)| b.ext.get::<Restored>())
        .flat_map(|copies| copies.0.iter().cloned())
        .collect()
}

async fn retire(core: &AsyncCx, copies: Vec<Backup>) {
    if copies.is_empty() {
        return;
    }
    let _ = core
        .services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            for copy in copies {
                if let Err(err) = copy.remove() {
                    tracing::warn!(target: "ned_core", "a restored recovery copy stays: {err}");
                }
            }
        })
        .await;
}

/// Internal buffer replacements do not count as a decision to discard the text.
pub(crate) fn release(cx: &mut Cx<'_>, buffer: BufferId) {
    if let Some(Restored(copies)) = cx.editor().buffers.get_mut(buffer).and_then(|b| b.ext.remove()) {
        cx.spawn(crate::TaskScope::Detached, "file.recover_cleanup", move |core| {
            Box::pin(async move { retire(&core, copies).await })
        });
    }
}

/// Only after the user confirmed exit or all replacement copies were written.
pub async fn release_on_exit(core: &AsyncCx) {
    if let Ok(copies) = core.read(|r| backups(r.editor())) {
        retire(core, copies).await;
    }
}

impl Session {
    pub fn label(&self) -> String {
        let when = describe_stamp(&self.stamp);
        match self.copies.len() {
            1 => format!("{when}: {}", shown(&self.copies[0])),
            n => format!("{when}: {n} files"),
        }
    }
}

fn shown(copy: &Copy) -> String {
    copy.file.as_ref().map_or_else(
        || copy.buffer.clone(),
        |file| ned_platform::path::shown(file).into_owned(),
    )
}

pub fn root(ed: &Editor) -> Option<PathBuf> {
    ed.state_dir().map(|state| state.join(DIR))
}

/// A hex view keeps every byte in its rows. Recover them as a draft so they cannot
/// replace the binary file. A copy of a pending Git edit can be empty after a deletion.
pub fn capture(ed: &Editor) -> Vec<Pending> {
    let (mut documents, notes) = capture_documents(ed, false);
    documents.extend(notes);
    documents
}

fn capture_documents(ed: &Editor, scratch_in_session: bool) -> (Vec<Pending>, Vec<Pending>) {
    let mut documents = Vec::new();
    let mut notes = Vec::new();
    for (id, b) in ed.buffers.iter() {
        let copies = if b.unsaved_file() && (b.file.is_some() || !b.text().is_empty() || b.untouched_copy()) {
            &mut documents
        } else if !scratch_in_session && b.unsaved_scratch() {
            &mut notes
        } else {
            continue;
        };
        let meta = b.form().recovery_meta();
        copies.push(Pending {
            name: Arc::clone(b.name()),
            file: b.file.as_ref().map(|file| file.path.clone()),
            text: b.recovery_text(),
            encoding: meta.encoding.name(),
            bom: meta.bom,
            eol: meta.eol,
            was: sync::state(ed, id)
                .and_then(sync::FileSync::file_meta)
                .map(|m| m.encoding.name()),
            disk: on_disk(ed, id),
        });
    }
    (documents, notes)
}

/// During a conflict the latest fingerprint may describe bytes the buffer never accepted.
fn on_disk(ed: &Editor, buffer: BufferId) -> Disk {
    match sync::state(ed, buffer) {
        Some(sync) if sync.conflict().is_none() && sync.unverified.is_none() => match sync.fingerprint() {
            Some(hash) => Disk::Bytes(hash),
            None if sync.not_on_disk() => Disk::Missing,
            None => Disk::Unknown,
        },
        _ => Disk::Unknown,
    }
}

/// Writes recovery copies on a separate I/O worker, even when file visits are stuck.
/// Cancellation waits for the current copy. At the deadline the worker stops after that copy
/// and the caller stops waiting at once.
pub async fn write_now(
    core: &AsyncCx,
    limit: Duration,
    cancel: &CancelToken,
) -> Result<Option<PathBuf>, CmdError> {
    write_on(
        core,
        &core.services().cpu.with_separate_io(),
        limit,
        cancel,
        false,
    )
    .await
}

/// A restart or a client exit can wait for a regular worker and be cancelled.
pub async fn write_for_client(
    core: &AsyncCx,
    limit: Duration,
    cancel: &CancelToken,
    scratch_in_session: bool,
) -> Result<Option<PathBuf>, CmdError> {
    write_on(core, &core.services().cpu, limit, cancel, scratch_in_session).await
}

async fn write_on(
    core: &AsyncCx,
    io: &CpuPool,
    limit: Duration,
    cancel: &CancelToken,
    scratch_in_session: bool,
) -> Result<Option<PathBuf>, CmdError> {
    let ((mut pending, notes), root) = core.read(|r| {
        (
            capture_documents(r.editor(), scratch_in_session),
            root(r.editor()),
        )
    })?;
    if pending.is_empty() && notes.is_empty() {
        return Ok(None);
    }
    let root = root.ok_or_else(|| CmdError::user("No state directory for recovery copies"))?;
    let stop = cancel.child();
    // Whoever sets it first decides: the worker starts the write, or a cancel leaves nothing to wait for.
    let begun = Arc::new(AtomicBool::new(false));
    let (job_stop, job_begun) = (stop.clone(), Arc::clone(&begun));
    let taken = SystemTime::now();
    let writing = io.run(Prio::Io, CancelToken::never(), move |_| {
        if job_begun.swap(true, Ordering::SeqCst) || job_stop.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        // A partial session keeps its first copies. Classify by name without probing a share.
        pending.sort_by_key(|copy| {
            copy.file.as_ref().is_some_and(|file| {
                ned_platform::fs::ssh::is_remote(file)
                    || ned_platform::path::share_server_in(
                        &file.to_string_lossy(),
                        ned_platform::path::Style::HOST,
                    )
                    .is_some()
            })
        });
        // A deadline can stop the writer between copies. Keep all files and drafts ahead of notes.
        pending.extend(notes);
        let session = rescue_format::Session::create(&root, taken)?;
        write_copies(&session, &pending, &job_stop)
    });
    let written = async {
        let mut writing = pin!(writing);
        tokio::select! {
            biased;
            written = &mut writing => written,
            () = cancel.cancelled() => {
                if !begun.swap(true, Ordering::SeqCst) {
                    return Err(Cancelled);
                }
                writing.await
            }
        }
    };
    let Ok(written) = tokio::time::timeout(limit, written).await else {
        stop.cancel();
        return Err(CmdError::user(format!(
            "Recovery copies took longer than {} ms",
            limit.as_millis()
        )));
    };
    cancel.check()?;
    let dir = written?.map_err(|err| CmdError::user(format!("Cannot write the recovery copies: {err}")))?;
    Ok(Some(dir))
}

/// Restores without selecting a window, preserving the layout across restarts.
pub async fn restore_all(core: &AsyncCx, dir: &Path) -> usize {
    let Some(session) = sessions(core).await.into_iter().find(|s| s.dir == dir) else {
        return 0;
    };
    let mut restored = 0;
    for copy in &session.copies {
        if restore_unshown(core, &session, copy).await {
            restored += 1;
        }
    }
    restored
}

/// Only the predecessor's drafts can be restored unasked. `None` means it wrote none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Predecessor(pub Option<PathBuf>);

/// Restores only a uniquely newest draft.
pub async fn restore_newest(core: &AsyncCx, file: &Path) -> bool {
    let only = core
        .read(|r| r.editor().ext.get::<Predecessor>().cloned())
        .ok()
        .flatten();
    let found = sessions(core).await;
    let mut matching = found
        .iter()
        .filter(|session| {
            only.as_ref()
                .is_none_or(|only| only.0.as_ref() == Some(&session.dir))
        })
        .flat_map(|session| session.copies.iter().map(move |copy| (session, copy)))
        .filter(|(_, copy)| copy.file.as_deref() == Some(file));
    let Some((session, copy)) = matching.next() else {
        return false;
    };
    // The random suffix distinguishes folders. Only the time orders drafts.
    if matching
        .next()
        .is_some_and(|(other, _)| stamp_time(&session.stamp) == stamp_time(&other.stamp))
    {
        return false;
    }
    restore_unshown(core, session, copy).await
}

/// Keep writing after a failed copy.
pub fn write_session(root: &Path, pending: &[Pending], now: SystemTime) -> io::Result<PathBuf> {
    write_copies(
        &rescue_format::Session::create(root, now)?,
        pending,
        &CancelToken::never(),
    )
}

fn write_copies(
    session: &rescue_format::Session,
    pending: &[Pending],
    stop: &CancelToken,
) -> io::Result<PathBuf> {
    let documents: Vec<rescue_format::Document<'_>> = pending
        .iter()
        .map(|copy| rescue_format::Document {
            buffer: &copy.name,
            file: copy.file.as_deref(),
            encoding: copy.encoding,
            bom: copy.bom,
            line_break: copy.eol.line_break(),
            was: copy.was,
            disk: copy.disk,
        })
        .collect();
    let written = session.write(&documents, || stop.is_cancelled(), &|i, out| {
        let text = &pending[i].text;
        text.chunks(0..text.len())
            .try_for_each(|chunk| out.write_all(chunk.as_bytes()))
    })?;
    let dir = session.dir().to_owned();
    let failed = written.iter().filter(|copy| copy.is_err()).count();
    if failed > 0 {
        tracing::warn!(
            target: "ned_core", dir = %dir.display(), failed, total = pending.len(),
            "{failed} of {} recovery copies failed", pending.len()
        );
    }
    for (copy, written) in pending.iter().zip(written) {
        written.map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", copy.name)))?;
    }
    tracing::info!(target: "ned_core", dir = %dir.display(), copies = pending.len(), "recovery session finished");
    Ok(dir)
}

fn describe_stamp(stamp: &str) -> String {
    if stamp_time(stamp).is_none() {
        return stamp.to_owned();
    }
    format!(
        "{}-{}-{} {}:{}:{} UTC",
        &stamp[0..4],
        &stamp[4..6],
        &stamp[6..8],
        &stamp[9..11],
        &stamp[11..13],
        &stamp[13..15]
    )
}

fn labels(found: &[Session]) -> Vec<Arc<str>> {
    let plain: Vec<String> = found.iter().map(Session::label).collect();
    plain
        .iter()
        .enumerate()
        .map(
            |(i, label)| match plain[..i].iter().filter(|other| *other == label).count() {
                0 => Arc::from(label.as_str()),
                n => Arc::from(format!("{label} ({})", n + 1)),
            },
        )
        .collect()
}

async fn stamps(core: &AsyncCx) -> Option<(PathBuf, Vec<String>)> {
    let root = core.read(|r| root(r.editor())).ok()??;
    let entries = core.services().vfs.list_dir(&root).await.ok()?;
    let mut stamps: Vec<String> = entries
        .iter()
        .filter(|entry| entry.stat.kind == ned_platform::fs::FileKind::Dir)
        .filter_map(|entry| entry.name.to_str())
        .filter(|name| stamp_time(name).is_some())
        .map(str::to_owned)
        .collect();
    // The fixed-width UTC time sorts first. Ties have a stable order in the picker.
    stamps.sort_unstable_by(|a, b| b.cmp(a));
    Some((root, stamps))
}

/// The sessions on disk with copies left, newest first.
pub async fn sessions(core: &AsyncCx) -> Vec<Session> {
    let Some((root, stamps)) = stamps(core).await else {
        return Vec::new();
    };
    let vfs = core.services().vfs.clone();
    let restored = core.read(|r| backups(r.editor())).unwrap_or_default();
    let mut found = Vec::with_capacity(stamps.len());
    for stamp in stamps {
        let dir = root.join(&stamp);
        let Ok(manifest) = vfs.read(&dir.join(MANIFEST)).await else {
            continue;
        };
        let mut copies = Vec::new();
        // The manifest is immutable. Each copy gets its final name only when complete.
        for copy in parse_manifest(&String::from_utf8_lossy(&manifest)) {
            // Another server can still recover this text if we crash before saving it.
            if let Ok(stat) = vfs.lstat(&dir.join(&copy.name)).await
                && !restored.iter().any(|b| {
                    b.dir == dir
                        && b.name == copy.name
                        && b.stat == stat
                        && b.stat.entry_time == stat.entry_time
                })
            {
                copies.push(copy);
            }
        }
        if !copies.is_empty() {
            found.push(Session { dir, stamp, copies });
        }
    }
    found
}

async fn forget(core: &AsyncCx, backup: Backup) -> io::Result<()> {
    if core.read(|r| r.editor().ending()).unwrap_or(true) {
        return Ok(());
    }
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| backup.remove())
        .await
        .map_err(|_| io::Error::other("cancelled"))?
}

pub async fn at_startup(core: &AsyncCx) {
    super::left_copies::at_startup(core).await;
    remove_old(core, SystemTime::now()).await;
    let found = sessions(core).await;
    let copies: usize = found.iter().map(|session| session.copies.len()).sum();
    if copies == 0 {
        return;
    }
    let text = match copies {
        1 => "1 recovery copy of unsaved text waits: \\[file.recover_session]".to_owned(),
        n => format!("{n} recovery copies of unsaved text wait: \\[file.recover_session]"),
    };
    if core.update(|cx| cx.editor().message(text)).is_err() {
        return;
    }
    let _ = core
        .services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            for session in found {
                for copy in session.copies {
                    if let Err(err) = rescue_format::announce(&session.dir, &copy.name) {
                        tracing::warn!(target: "ned_core", "cannot mark a recovery copy as announced: {err}");
                    }
                }
            }
        })
        .await;
}

/// The folder date only rules out recent sessions. Each copy expires from its first announcement.
async fn remove_old(core: &AsyncCx, now: SystemTime) {
    let Some((root, stamps)) = stamps(core).await else {
        return;
    };
    let Some(cutoff) = now.checked_sub(MAX_AGE) else {
        return;
    };
    let restored = core.read(|r| backups(r.editor())).unwrap_or_default();
    let old: Vec<PathBuf> = stamps
        .into_iter()
        .filter(|stamp| stamp_time(stamp).is_some_and(|at| at < cutoff))
        .map(|stamp| root.join(stamp))
        .filter(|dir| !restored.iter().any(|b| b.dir == *dir))
        .collect();
    if old.is_empty() {
        return;
    }
    let removing = core.services().cpu.run(Prio::Io, CancelToken::never(), move |_| {
        for dir in old {
            if let Err(err) = rescue_format::expire(&dir, cutoff) {
                tracing::warn!(target: "ned_core", "an old recovery session stays: {err}");
            }
        }
    });
    let _ = removing.await;
}

async fn restore_unshown(core: &AsyncCx, session: &Session, copy: &Copy) -> bool {
    match restore(core, None, session, copy, Over::Source, &CancelToken::never()).await {
        Ok(_) => true,
        Err(err) => {
            let _ = core.update(|cx| cx.editor().report_error(&shown(copy), &err));
            false
        }
    }
}

/// Drafts always use UTF-8, even when the file uses another encoding.
/// Substituting replacement characters could lose the original bytes on the next save.
async fn read_copy(
    core: &AsyncCx,
    session: &Session,
    copy: &Copy,
    cancel: &CancelToken,
) -> Result<(Backup, Text), CmdError> {
    let path = session.dir.join(&copy.name);
    let vfs = &core.services().vfs;
    let failed = |err| CmdError::user(format!("Cannot read the copy of {}: {err}", shown(copy)));
    let stat = vfs.lstat(&path).await.map_err(failed)?;
    let bytes = vfs.read(&path).await.map_err(failed)?;
    let (text, hash) = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            std::str::from_utf8(&bytes).map(|s| (Text::from(s), xxh3_128(&bytes)))
        })
        .await?
        .map_err(|_| {
            CmdError::user(format!(
                "Invalid UTF-8 in recovery copy {}",
                ned_platform::path::shown(&path)
            ))
        })?;
    let backup = Backup {
        dir: session.dir.clone(),
        name: copy.name.clone(),
        stat,
        hash,
    };
    Ok((backup, text))
}

/// The encoding on disk can differ from the one chosen for the next save.
fn file_encoding(copy: &Copy) -> Result<&'static encoding_rs::Encoding, CmdError> {
    let name = copy.was.as_deref().unwrap_or(&copy.encoding);
    encoding::named(name)
        .map(|(encoding, _)| encoding)
        .ok_or_else(|| CmdError::user(format!("Unknown encoding: {name}")))
}

fn disk_text(bytes: &[u8], copy: &Copy) -> Text {
    let decoded = match copy.was.as_deref().and_then(encoding::named) {
        Some((source, _)) => encoding::decode_in(bytes, source),
        None => encoding::decode_again(bytes, copy_meta(copy).unwrap_or_default().into()),
    };
    decoded.map_or_else(
        |_| Text::from(String::from_utf8_lossy(bytes).as_ref()),
        |(text, _)| text,
    )
}

enum Compared {
    Buffer(Text, Over),
    File(Option<Bytes>),
}

async fn compared(core: &AsyncCx, copy: &Copy) -> Result<Compared, CmdError> {
    let Some(file) = &copy.file else {
        return Ok(Compared::File(None));
    };
    let visiting = |path: &Path| {
        core.read(|r| {
            let ed = r.editor();
            let buffer = ed.buffers.visiting(path)?;
            Some((buffer, visit::bound_path(ed, buffer)?.to_owned()))
        })
    };
    let mut open = visiting(file)?;
    if open.is_none()
        && !ned_platform::fs::ssh::is_remote(file)
        && let Ok(real) = core.services().vfs.canonicalize(file).await
    {
        open = visiting(&real)?;
    }
    if let Some((buffer, bound)) = open {
        visit::check_binding(core, buffer, &bound, file, &CancelToken::never()).await?;
        let open = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(buffer);
            let b = ed.buffers.get(buffer)?;
            let text = !b.flags.contains(BufferFlags::LOADING) && !sync::state(ed, buffer)?.is_raw();
            text.then(|| Compared::Buffer(b.text().clone(), Over::Buffer(buffer, b.version(), b.form())))
        })?;
        if let Some(open) = open {
            return Ok(open);
        }
    }
    let read = core.services().vfs.read(file);
    let original = if ned_platform::fs::ssh::is_remote(file) {
        tokio::time::timeout(Duration::from_secs(30), read)
            .await
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
    } else {
        read.await
    };
    match ned_platform::fs::if_present(original) {
        Ok(bytes) => Ok(Compared::File(bytes)),
        Err(err) => Err(CmdError::user(format!("Cannot read {}: {err}", shown(copy)))),
    }
}

#[derive(Debug)]
struct Review {
    index: usize,
    over: Over,
    backup: Backup,
}

async fn diffs(
    core: &AsyncCx,
    session: &Session,
    cancel: &CancelToken,
) -> Result<(String, Vec<Review>), CmdError> {
    let mut read = Vec::with_capacity(session.copies.len());
    let mut notices = String::new();
    for (i, copy) in session.copies.iter().enumerate() {
        cancel.check()?;
        let draft = async {
            let kept = read_copy(core, session, copy, cancel).await?;
            let old = compared(core, copy).await?;
            Ok::<_, CmdError>((i, copy.clone(), old, kept))
        };
        match cancellable(cancel, draft).await? {
            Ok(entry) => read.push(entry),
            Err(err) => {
                let _ = writeln!(notices, "{err}");
            }
        }
    }
    if read.is_empty() {
        return Err(CmdError::user(notices.trim_end().to_owned()));
    }
    let building = move |cancel: &CancelToken| -> Result<_, Cancelled> {
        let mut out = notices;
        let mut available = Vec::with_capacity(read.len());
        for (index, copy, old, (backup, kept)) in read {
            let shown = shown(&copy);
            let (old, over, what) = match old {
                Compared::Buffer(text, over) => (text, over, "buffer"),
                Compared::File(None) => (Text::default(), Over::File(Disk::Missing), "file"),
                Compared::File(Some(bytes)) => (
                    disk_text(&bytes, &copy),
                    Over::File(Disk::Bytes(xxh3_128(&bytes))),
                    "file",
                ),
            };
            available.push(Review { index, over, backup });
            let diff = unified(&old, &kept, &shown, &format!("{shown} (recovery copy)"), cancel)?;
            if diff.is_empty() {
                let _ = writeln!(out, "{shown}: the copy is the {what}'s text");
            } else {
                out.push_str(&diff);
            }
        }
        Ok((out, available))
    };
    Ok(core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), building)
        .await??)
}

/// Keep the diff beside restored files. On cancellation close only a preview we opened.
struct DiffPreview {
    core: crate::runtime::CoreSender,
    opened: Option<(ViewId, BufferId)>,
}

impl Drop for DiffPreview {
    fn drop(&mut self) {
        if let Some((view, popup)) = self.opened {
            self.core.apply("dismiss recovery diff", move |cx| {
                let ed = cx.editor();
                if ed.views.get(view).is_some_and(|v| v.buffer == popup) {
                    let _ = ops::quit(ed, view);
                }
            });
        }
    }
}

fn show_diffs(cx: &mut Cx<'_>, sender: ViewId, text: &str) -> Result<DiffPreview, CmdError> {
    let ed = cx.editor();
    let popup = match ed.buffers.find(crate::files::DIFF_KIND, DIFF_BUFFER) {
        Some(existing) => existing,
        None => {
            ed.create_buffer(BufferSpec::new(DIFF_BUFFER, BufferKind::Special).tool(crate::files::DIFF_KIND))
        }
    };
    ed.flush(popup);
    let len = ed.buffers.get(popup).map_or(0, |b| b.text().len());
    cx.edit_with(popup, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(0..len, text))
        .map_err(|err| CmdError::user(err.to_string()))?;
    let ed = cx.editor();
    if let Some(b) = ed.buffers.get_mut(popup) {
        b.flags.insert(BufferFlags::READ_ONLY);
    }
    if let Some(mode) = ed.reg.modes.id("diff") {
        set_major(cx, popup, mode)?;
    }
    let previous = cx.editor().view_showing(popup);
    let action = DisplayAction::BottomPopup;
    let view = display_unselected(cx, sender, popup, action, DisplayParams::POPUP);
    Ok(DiffPreview {
        core: cx.services().core.clone(),
        opened: view.filter(|&v| Some(v) != previous).map(|v| (v, popup)),
    })
}

/// What a restore may write over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Over {
    /// Without confirmation, require an unedited buffer and the original file or a missing one.
    Source,
    /// The user saw this buffer at this revision with these text settings.
    Buffer(BufferId, Version, encoding::FileForm),
    /// The user reviewed a diff against this file on disk.
    File(Disk),
}

/// Restores text and file settings without saving. The text change is undoable.
pub async fn restore(
    core: &AsyncCx,
    view: Option<ViewId>,
    session: &Session,
    copy: &Copy,
    over: Over,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    restore_checked(core, view, session, copy, over, None, cancel).await
}

async fn restore_checked(
    core: &AsyncCx,
    view: Option<ViewId>,
    session: &Session,
    copy: &Copy,
    over: Over,
    reviewed: Option<&Backup>,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    let target =
        copy_meta(copy).ok_or_else(|| CmdError::user(format!("Unknown encoding: {}", copy.encoding)))?;
    let (backup, kept) = cancellable(cancel, read_copy(core, session, copy, cancel)).await??;
    // A replacement copy can have the same length and modification time as the one we displayed.
    if reviewed.is_some_and(|b| {
        b.stat != backup.stat || b.stat.entry_time != backup.stat.entry_time || b.hash != backup.hash
    }) {
        return Err(CmdError::user(format!(
            "The recovery copy of {} changed since the diff",
            shown(copy)
        )));
    }
    let Some(file) = &copy.file else {
        let plan = plan(core, Text::default(), Version::ZERO, kept, cancel).await?;
        cancel.check()?;
        return restore_untitled(core, view, target, plan, backup);
    };
    let source = file_encoding(copy)?;
    let buffer = match (over, view) {
        // Do not reopen a file the user closed while the question was pending.
        (Over::Buffer(seen, ..), _) => seen,
        (_, Some(view)) => visit::find(core, view, file, cancel).await?,
        (_, None) => visit::find_noselect(core, file, cancel).await?,
    };
    let bound = core
        .read(|r| visit::bound_path(r.editor(), buffer).map(Path::to_owned))?
        .ok_or_else(|| CmdError::user("The buffer visits no file"))?;
    visit::check_binding(core, buffer, &bound, file, cancel).await?;
    // The same bytes can be valid in two encodings. Reopen only a clean file, never
    // the open buffer the user reviewed, which may have edits of its own.
    if !matches!(over, Over::Buffer(..)) {
        let reopen = core.update(|cx| {
            let ed = cx.editor();
            may_replace(ed, buffer, &bound, copy, over, None)?;
            Ok::<_, CmdError>(
                sync::state(ed, buffer)
                    .is_some_and(|s| s.is_raw() || !s.not_on_disk() && s.disk_meta().encoding != source),
            )
        })??;
        if reopen && revert::reopen(core, buffer, source, cancel).await? == revert::Reverted::Declined {
            return Err(CmdError::Cancelled);
        }
    }
    let (from, version, form) = core.update(|cx| {
        let ed = cx.editor();
        may_replace(ed, buffer, &bound, copy, over, None)?;
        let b = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?;
        Ok::<_, CmdError>((b.text().clone(), b.version(), b.form()))
    })??;
    let plan = plan(core, from, version, kept, cancel).await?;
    let now = match over {
        Over::Source | Over::File(_) => Some(held(core, file, cancel).await?),
        // The diff was made against the buffer, whatever its file holds.
        Over::Buffer(..) => None,
    };
    visit::check_binding(core, buffer, &bound, file, cancel).await?;
    core.update(|cx| {
        let ed = cx.editor();
        // The text version misses changes to the file and its settings.
        may_replace(ed, buffer, &bound, copy, over, now)?;
        if ed.buffers.get(buffer).is_some_and(|b| chosen_since(b, form)) {
            return Err(edited());
        }
        if sync::state(ed, buffer).is_none_or(sync::FileSync::is_raw) {
            return Err(edited());
        }
        let placed = crate::session::restore::placed_windows(ed, buffer);
        apply(cx, buffer, plan)?;
        crate::session::restore::text_recovered(cx.editor(), buffer, placed);
        let b = cx.editor().buffers.get_mut(buffer).ok_or(CmdError::Cancelled)?;
        encoding::choose(b, target);
        b.ext.get_or_default::<Restored>().0.push(backup);
        if matches!(over, Over::Buffer(..))
            && let Some(view) = view
        {
            cx.editor().show_buffer(view, buffer);
        }
        Ok(())
    })??;
    Ok(buffer)
}

fn restore_untitled(
    core: &AsyncCx,
    view: Option<ViewId>,
    target: TextMeta,
    plan: FileChange,
    backup: Backup,
) -> Result<BufferId, CmdError> {
    core.update(|cx| {
        let ed = cx.editor();
        still_serving(ed)?;
        let dir = view
            .and_then(|view| ed.buffers.get(ed.views.get(view)?.buffer))
            .map(|b| b.dir.clone())
            .unwrap_or_default();
        let buffer = context::untitled(ed, dir);
        apply(cx, buffer, plan)?;
        let ed = cx.editor();
        let b = ed.buffers.get_mut(buffer).ok_or(CmdError::Cancelled)?;
        encoding::choose(b, target);
        b.ext.get_or_default::<Restored>().0.push(backup);
        if let Some(view) = view {
            ed.show_buffer(view, buffer);
        }
        cx.emit(EventKind::BufferCreated, Some(buffer), Vec::new());
        Ok(buffer)
    })?
}

async fn held(core: &AsyncCx, file: &Path, cancel: &CancelToken) -> Result<Disk, CmdError> {
    let read = cancellable(cancel, sync::fingerprint_of(core, file)).await?;
    ned_platform::fs::if_present(read)
        .map(|hash| hash.map_or(Disk::Missing, Disk::Bytes))
        .map_err(|err| CmdError::user(format!("Cannot read {}: {err}", ned_platform::path::shown(file))))
}

/// Check the file again just before applying the edit. The watcher may still be behind.
fn may_replace(
    ed: &mut Editor,
    buffer: BufferId,
    bound: &Path,
    copy: &Copy,
    over: Over,
    now: Option<Disk>,
) -> CmdResult {
    still_serving(ed)?;
    ed.flush(buffer);
    let b = ed
        .buffers
        .get(buffer)
        .ok_or_else(|| CmdError::user("The buffer went away"))?;
    // The buffer may visit the same file under a different spelling.
    if visit::bound_path(ed, buffer) != Some(bound) {
        return Err(CmdError::user("The buffer visits no file"));
    }
    // A save still running its hooks would include the restored text in its
    // snapshot, writing a draft the user only asked to review.
    if super::save::save_in_progress(b) {
        return Err(CmdError::user(
            "Wait for the save to finish before recovering this file",
        ));
    }
    let seen_by_buffer = on_disk(ed, buffer);
    let both = |wanted: &dyn Fn(Disk) -> bool| wanted(seen_by_buffer) && now.is_none_or(wanted);
    match over {
        // An encoding chosen meanwhile is an edit too.
        Over::Source if b.unsaved_file() => Err(edited()),
        Over::Source if both(&|disk| disk == Disk::Missing || disk == copy.disk && disk != Disk::Unknown) => {
            Ok(())
        }
        Over::Source => Err(CmdError::user("Changed on disk since its recovery copy was made")),
        Over::Buffer(seen, version, form) if (seen, version, form) == (buffer, b.version(), b.form()) => {
            Ok(())
        }
        Over::File(seen) if both(&|disk| disk == seen) && !b.unsaved_file() => Ok(()),
        Over::Buffer(..) | Over::File(_) => Err(CmdError::user(format!(
            "{} changed since its diff was shown",
            shown(copy)
        ))),
    }
}

fn edited() -> CmdError {
    CmdError::user("Edited while its recovery copy loaded; \\[file.recover_session] still has the copy")
}

fn still_serving(ed: &Editor) -> CmdResult {
    if ed.ending() {
        return Err(CmdError::user("The editor is ending; the recovery copy stays"));
    }
    Ok(())
}

async fn plan(
    core: &AsyncCx,
    from: Text,
    version: Version,
    kept: Text,
    cancel: &CancelToken,
) -> Result<FileChange, CmdError> {
    let planning = move |cancel: &CancelToken| FileChange::reload(&from, &kept, version, cancel);
    Ok(core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), planning)
        .await??)
}

fn apply(cx: &mut Cx<'_>, buffer: BufferId, plan: FileChange) -> CmdResult {
    let mut tx = cx
        .edit_with(buffer, Origin::User, Caps::WRITABLE)
        .map_err(|err| CmdError::user(err.to_string()))?;
    plan.apply(&mut tx)
        .map_err(|err| err.on_stale(|| CmdError::user("The buffer changed meanwhile; try again")))
}

/// Late EditorConfig defaults on a new file do not count as user choices.
fn chosen_since(b: &crate::Buffer, before: encoding::FileForm) -> bool {
    b.form() != before && b.form().chosen()
}

fn copy_meta(copy: &Copy) -> Option<TextMeta> {
    let (encoding, _) = encoding::named(&copy.encoding)?;
    let eol = match copy.line_break {
        "\r\n" => Eol::CrLf,
        "\r" => Eol::Cr,
        _ => Eol::Lf,
    };
    Some(TextMeta {
        encoding,
        bom: copy.bom,
        eol,
    })
}

fn recover_session(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let mut found = sessions(&core).await;
        if found.is_empty() {
            return Err(CmdError::user("No recovery copies wait"));
        }
        let session = if found.len() == 1 {
            found.remove(0)
        } else {
            let labels: Arc<[Arc<str>]> = labels(&found).into();
            let spec = ArgSpec::Choose {
                prompt: Arc::from("Recover the session of: "),
                source: SourceSpec::Static(Arc::clone(&labels)),
            };
            let ArgValue::Text(chosen) = ask(&core, Asker::of(&inv), &spec, None).await? else {
                return Ok(());
            };
            let at = labels
                .iter()
                .position(|label| *label == chosen)
                .ok_or_else(|| CmdError::user("No such session"))?;
            found.swap_remove(at)
        };
        let (text, available) = diffs(&core, &session, &inv.cancel).await?;
        let window = core.read(|r| window_for_files(r.editor(), inv.view))?;
        // display_unselected protects both the restore destination and the selected popup.
        let mut preview = core.update(|cx| show_diffs(cx, window.unwrap_or(inv.view), &text))??;
        let (mut restored, mut deleted) = (0_usize, 0_usize);
        for Review { index, over, backup } in available {
            let copy = &session.copies[index];
            let file = shown(copy);
            if yes(&core, &inv, format!("Restore the copy of {file}? ")).await? {
                let view = core.read(|r| window.filter(|view| r.editor().views.get(*view).is_some()))?;
                let buffer =
                    restore_checked(&core, view, &session, copy, over, Some(&backup), &inv.cancel).await?;
                preview.opened = None;
                if let Some(view) = view.filter(|&v| v != inv.view) {
                    core.update(|cx| {
                        let ed = cx.editor();
                        if ed.views.get(view).is_some_and(|v| v.buffer == buffer) {
                            let _ = ops::select(ed, view);
                        }
                    })?;
                }
                restored += 1;
                continue;
            } else if yes(&core, &inv, format!("Delete the copy of {file}? ")).await? {
                deleted += 1;
            } else {
                continue;
            }
            forget(&core, backup)
                .await
                .map_err(|err| CmdError::user(format!("The copy of {file} stays: {err}")))?;
        }
        let kept = session.copies.len() - restored - deleted;
        core.update(|cx| {
            cx.editor().message(format!(
                "Recovery: {restored} restored (not saved), {deleted} deleted, {kept} kept"
            ));
        })?;
        Ok(())
    })
}

fn window_for_files(ed: &Editor, view: ViewId) -> Option<ViewId> {
    match ed.views.get(view)?.role {
        ViewRole::Popup { .. } => side::main_window(ed, view),
        _ => Some(view),
    }
}

async fn yes(core: &AsyncCx, inv: &Invocation, prompt: String) -> Result<bool, CmdError> {
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(prompt),
    };
    Ok(ask(core, Asker::of(inv), &spec, None).await? == ArgValue::Bool(true))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "file.recover_session",
        "Restore the unsaved text ned kept when it ended without asking, shown as diffs against the files.",
        Handler::Async(recover_session),
    ))?;
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the tests write their fixtures and read the copies back on the test thread"
)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ned_platform::dirs::Dirs;
    use ned_platform::fs::{RemoveOpts, ops};

    use super::*;
    use crate::buffer::lifecycle::keep_all_unsaved;
    use crate::server::tests::TestCore;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Scratch {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ned-test-recover-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            ops::create_dir_all_mode(&dir, 0o700).expect("a scratch directory");
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = ops::remove(&self.0, RemoveOpts { recursive: true });
        }
    }

    fn pending(name: &str, file: &Path, text: &str) -> Pending {
        Pending {
            name: Arc::from(name),
            file: Some(file.to_path_buf()),
            text: Text::from(text),
            encoding: "UTF-8",
            bom: false,
            eol: Eol::Lf,
            was: None,
            disk: std::fs::read(file).map_or(Disk::Missing, |bytes| Disk::Bytes(xxh3_128(&bytes))),
        }
    }

    #[test]
    fn exit_writes_local_files_first_even_when_all_io_workers_are_busy() {
        visit::tests::with_file("recover-busy", async |t, first, path, cancel| {
            let dir = path.parent().unwrap();
            std::fs::write(dir.join("local"), "saved\n").unwrap();
            let second = visit::find_noselect(&t.core, &dir.join("local"), cancel)
                .await
                .unwrap();
            t.update(|cx| {
                cx.editor()
                    .ext
                    .insert(Dirs::under(dir, "ned-test-recover").unwrap());
                let b = cx.editor().buffers.get_mut(first).unwrap();
                b.file.as_mut().unwrap().path = "/ssh:host:/notes".into();
                let scratch = cx.editor().buffers.by_name("scratch").unwrap();
                for id in [scratch, first, second] {
                    cx.edit(id).unwrap().insert(0, "x").unwrap();
                    crate::edit::commit::commit_buffer(cx, id);
                }
            });
            let _busy = t.hold(Prio::Io);
            let session = write_now(&t.core, Duration::from_secs(2), &CancelToken::never())
                .await
                .unwrap()
                .unwrap();
            let copies = parse_manifest(&std::fs::read_to_string(session.join(MANIFEST)).unwrap());
            assert_eq!(copies.len(), 3);
            assert_eq!(copies[2].buffer, "scratch");
            assert_eq!(copies[0].file, Some(dir.join("local")));
            assert_eq!(copies[1].file.as_deref(), Some(Path::new("/ssh:host:/notes")));
        });
    }

    #[test]
    fn a_recovery_session_records_the_exact_file_and_private_copy() {
        let scratch = Scratch::new();
        let root = scratch.0.join(DIR);
        let file = scratch.0.join("a\tb.rs");
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_762_856_430);
        let dir = write_session(&root, &[pending("a.rs<2>", &file, "fn main() {}\n")], at).expect("written");
        let name = |dir: &Path| dir.file_name().expect("a name").to_string_lossy().into_owned();
        assert_eq!(
            (dir.parent(), stamp_time(&name(&dir))),
            (Some(root.as_path()), Some(at))
        );
        let manifest = std::fs::read_to_string(dir.join(MANIFEST)).expect("a manifest");
        assert!(manifest.starts_with("# copy\tbuffer\tfile"), "{manifest}");
        let copies = parse_manifest(&manifest);
        assert_eq!(
            copies,
            [Copy {
                // `a.rs_2_` on Windows, whose names refuse `<>`.
                name: format!("01-{}", ned_platform::fs::rescue_format::file_name("a.rs<2>")),
                buffer: "a.rs<2>".to_owned(),
                file: Some(file.clone()),
                encoding: "UTF-8".to_owned(),
                bom: false,
                line_break: "\n",
                was: None,
                disk: Disk::Missing,
            }]
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(&copies[0].name)).expect("the copy"),
            "fn main() {}\n"
        );
        if !ned_platform::RUNNING_ON_WINDOWS {
            let meta = std::fs::metadata(dir.join(&copies[0].name)).expect("a copy");
            let mode = ned_platform::fs::local::stat_of(&meta).mode;
            assert_eq!(mode & 0o777, 0o600, "copies are private");
        }
    }

    #[test]
    fn failed_recovery_copies_block_restart_but_later_copies_are_kept() {
        let scratch = Scratch::new();
        let session = rescue_format::Session::create(&scratch.0, SystemTime::UNIX_EPOCH).expect("session");
        let dir = session.dir().to_owned();
        // Block both the requested name and the fallback for the first two copies.
        for name in ["01-a", "01-buffer", "02-b", "02-buffer"] {
            std::fs::write(dir.join(format!("{name}.part")), "").expect("block copy");
        }
        let copies = ["a", "b", "c"].map(|name| pending(name, &scratch.0.join(name), name));
        let err =
            write_copies(&session, &copies, &CancelToken::never()).expect_err("restart needs every copy");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        let manifest = std::fs::read_to_string(dir.join(MANIFEST)).expect("manifest");
        assert_eq!(manifest.lines().filter(|line| line.starts_with("-\t")).count(), 2);
        let kept = parse_manifest(&manifest);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].file.as_deref(), Some(scratch.0.join("c").as_path()));
        assert_eq!(
            std::fs::read_to_string(dir.join(&kept[0].name)).expect("copy"),
            "c"
        );
    }

    #[test]
    fn a_damaged_draft_is_never_restored_with_replacement_characters() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes");
        std::fs::write(&file, "saved").unwrap();
        let copies = [
            pending("notes", &file, "draft"),
            pending("other", &scratch.0.join("other"), "valid draft"),
        ];
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let buffer = visited(&t, &file).await;
            let dir = write_session(&t.read(root).unwrap(), &copies, SystemTime::now()).unwrap();
            let session = sessions(&t.core).await.remove(0);
            let path = dir.join(&session.copies[0].name);
            let damaged = b"truncated \xe2\x82";
            std::fs::write(&path, damaged).unwrap();

            let (diff, reviews) = diffs(&t.core, &session, &CancelToken::never()).await.unwrap();
            assert!(
                diff.contains("Invalid UTF-8") && diff.contains("valid draft"),
                "{diff}"
            );
            assert_eq!(reviews.len(), 1);
            assert_eq!(reviews[0].index, 1);

            assert_eq!(restore_all(&t.core, &dir).await, 1);
            assert_eq!(text_of(&t, buffer), "saved");
            assert_eq!(std::fs::read(&path).unwrap(), damaged);
        });
    }

    #[test]
    fn a_missing_copy_does_not_hide_the_surviving_diff() {
        let scratch = Scratch::new();
        let t = TestCore::new();
        let pending = [
            pending("a", &scratch.0.join("a"), "first\n"),
            pending("b", &scratch.0.join("b"), "second\n"),
        ];
        let dir = write_session(&scratch.0, &pending, SystemTime::now()).unwrap();
        let copies = parse_manifest(&std::fs::read_to_string(dir.join(MANIFEST)).unwrap());
        std::fs::remove_file(dir.join(&copies[0].name)).unwrap();
        let session = Session {
            dir,
            stamp: String::new(),
            copies,
        };
        let (text, available) =
            t.rt.block_on(diffs(&t.core, &session, &CancelToken::never()))
                .unwrap();
        assert!(text.contains("second"));
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].index, 1);
        assert_eq!(available[0].over, Over::File(Disk::Missing));
        let second = session.copies[1].file.clone().unwrap();
        std::fs::create_dir(&second).unwrap();
        let err =
            t.rt.block_on(diffs(&t.core, &session, &CancelToken::never()))
                .unwrap_err();
        assert!(
            err.to_string()
                .contains(ned_platform::path::shown(&second).as_ref())
        );
    }

    #[test]
    fn a_failed_manifest_write_keeps_the_manifest_and_both_copies() {
        let scratch = Scratch::new();
        let session = rescue_format::Session::create(&scratch.0, SystemTime::now()).unwrap();
        let pending = [
            pending("a", &scratch.0.join("a"), "one"),
            pending("b", &scratch.0.join("b"), "two"),
        ];
        let dir = write_copies(&session, &pending, &CancelToken::never()).unwrap();
        let manifest = std::fs::read_to_string(dir.join(MANIFEST)).unwrap();
        let copies = parse_manifest(&manifest);
        let err = write_copies(&session, &pending, &CancelToken::never()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(dir.join(MANIFEST)).unwrap(), manifest);
        assert_eq!(std::fs::read(dir.join(&copies[0].name)).unwrap(), b"one");
        assert_eq!(std::fs::read(dir.join(&copies[1].name)).unwrap(), b"two");
        rescue_format::remove_copy(&dir, &copies[0].name).unwrap();
        assert!(!dir.join(&copies[0].name).exists());
        assert_eq!(std::fs::read_to_string(dir.join(MANIFEST)).unwrap(), manifest);
        assert_eq!(std::fs::read(dir.join(&copies[1].name)).unwrap(), b"two");
    }

    #[test]
    fn old_sessions_go_and_nothing_else() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let root = t.read(root).expect("a state directory");
            let recent = pending("a.txt", &scratch.0.join("a.txt"), "a\n");
            let dir = write_session(&root, &[recent], SystemTime::now()).expect("written");
            let then = SystemTime::now() - MAX_AGE - Duration::from_secs(60);
            let old = pending("a.txt", &scratch.0.join("a.txt"), "a\n");
            let old = write_session(&root, &[old], then).expect("written");
            let cut_off = root.join("20200101T000000.000000000Z-0123456789abcdef");
            std::fs::create_dir(&cut_off).expect("a directory");
            std::fs::write(cut_off.join("01-x.part"), "").expect("a part");
            // Without the random suffix this directory is outside recovery.
            let unrelated = root.join("20200101T000000.000000000Z");
            std::fs::create_dir(&unrelated).unwrap();
            std::fs::write(unrelated.join("01-x"), "a text").unwrap();
            let regular = root.join("20200102T000000.000000000Z-0123456789abcdef");
            std::fs::write(&regular, "unrelated").unwrap();
            at_startup(&t.core).await;
            assert!(old.exists(), "an old draft gets its first announcement");
            assert!(!cut_off.exists(), "an old session goes without a MANIFEST too");
            assert!(dir.exists(), "a recent one stays");
            let now = SystemTime::now();
            remove_old(&t.core, now + MAX_AGE - Duration::from_secs(60)).await;
            assert!(old.exists() && dir.exists());
            let later = pending("later", &scratch.0.join("later"), "later");
            let unseen = write_session(&root, &[later], now).unwrap();
            remove_old(&t.core, now + MAX_AGE + Duration::from_secs(60)).await;
            assert!(!old.exists() && !dir.exists());
            assert!(unseen.exists(), "a copy no start has announced stays");
            assert!(unrelated.join("01-x").is_file() && regular.is_file());
        });
    }

    #[test]
    fn a_restart_leaves_a_buffer_edited_before_its_copy_loaded() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved\n").expect("a file");
        let local = tokio::task::LocalSet::new();
        local.block_on(&t.rt, async {
            let root = t.read(root).expect("a state directory");
            let dir = write_session(
                &root,
                &[pending("notes.txt", &file, "unsaved\n")],
                SystemTime::now(),
            )
            .expect("written");
            let b = visit::find_noselect(&t.core, &file, &CancelToken::never())
                .await
                .expect("visited");
            t.update(|cx| {
                cx.edit(b)
                    .expect("the buffer")
                    .insert(0, "typed ")
                    .expect("typed");
                crate::edit::commit::commit_buffer(cx, b);
            });
            assert_eq!(restore_all(&t.core, &dir).await, 0);
            t.read(|ed| {
                let text = ed.buffers.get(b).expect("the buffer").text();
                assert_eq!(text.slice(0..text.len()).to_string(), "typed saved\n");
            });
            assert_eq!(
                sessions(&t.core).await.len(),
                1,
                "the copy stays for file.recover_session"
            );
        });
    }

    #[test]
    fn equally_recent_drafts_wait_for_a_choice() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("new.rs");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let root = t.read(root).unwrap();
            let at = SystemTime::now();
            for text in ["one", "two"] {
                write_session(&root, &[pending("new.rs", &file, text)], at).unwrap();
            }
            assert!(!restore_newest(&t.core, &file).await);
            let found = sessions(&t.core).await;
            assert_eq!(found.len(), 2);
            let offered = labels(&found);
            assert_ne!(offered[0], offered[1]);
            assert!(t.read(|ed| ed.buffers.visiting(&file).is_none()));
        });
    }

    #[test]
    fn a_never_saved_file_comes_back_with_its_encoding_bom_and_line_ending() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let (new, saved) = (scratch.0.join("new.txt"), scratch.0.join("saved.txt"));
        std::fs::write(&saved, "saved\n").expect("a file");
        let utf16 = |name: &str, file: &Path| Pending {
            encoding: "UTF-16LE",
            bom: true,
            eol: Eol::CrLf,
            ..pending(name, file, "one\r\ntwo\r\n")
        };
        let local = tokio::task::LocalSet::new();
        local.block_on(&t.rt, async {
            let root = t.read(root).expect("a state directory");
            let at = SystemTime::now();
            let older = write_session(&root, &[pending("new.txt", &new, "older")], at).unwrap();
            let pending = [
                utf16("new.txt", &new),
                Pending {
                    was: Some("UTF-8"),
                    ..utf16("saved.txt", &saved)
                },
            ];
            write_session(&root, &pending, at + Duration::from_micros(1)).expect("written");
            assert!(
                restore_newest(&t.core, &new).await,
                "the new file's copy came back"
            );
            assert!(
                restore_newest(&t.core, &saved).await,
                "the saved file's copy came back"
            );
            t.read(|ed| {
                let meta = |name: &str| {
                    let b = ed.buffers.by_name(name).and_then(|b| ed.buffers.get(b));
                    let b = b.expect("a buffer");
                    assert_eq!(b.text().slice(0..b.text().len()).to_cow(), "one\r\ntwo\r\n");
                    *b.meta()
                };
                assert_eq!(
                    meta("new.txt"),
                    TextMeta {
                        encoding: encoding_rs::UTF_16LE,
                        bom: true,
                        eol: Eol::CrLf,
                    },
                    "a file never saved gets its settings back"
                );
                assert_eq!(
                    meta("saved.txt"),
                    meta("new.txt"),
                    "the pending choice comes back too"
                );
            });
            assert!(!new.exists(), "nothing written to disk");
            let left = sessions(&t.core).await;
            assert_eq!(left.len(), 1);
            assert_eq!(left[0].dir, older);
            // An empty draft can hold just the settings, which must survive late defaults.
            let empty = scratch.0.join("empty.txt");
            let copy = Pending {
                text: Text::from(""),
                ..utf16("empty.txt", &empty)
            };
            write_session(&root, &[copy], SystemTime::now()).expect("written");
            assert!(
                restore_newest(&t.core, &empty).await,
                "the empty file's copy came back"
            );
            let b = t.read(|ed| ed.buffers.by_name("empty.txt")).expect("a buffer");
            t.update(|cx| crate::files::context::new_file_meta_of(cx.editor(), b));
            assert_eq!(
                t.read(|ed| ed.buffers.get(b).map(|b| *b.meta())),
                Some(TextMeta {
                    encoding: encoding_rs::UTF_16LE,
                    bom: true,
                    eol: Eol::CrLf,
                }),
                "the recovered settings stay"
            );
            // A copy whose settings match the provisional ones keeps them too when other defaults land.
            let plain = scratch.0.join("plain.txt");
            let copy = Pending {
                text: Text::from(""),
                encoding: "UTF-8",
                bom: false,
                eol: Eol::Lf,
                ..utf16("plain.txt", &plain)
            };
            write_session(&root, &[copy], SystemTime::now()).expect("written");
            assert!(
                restore_newest(&t.core, &plain).await,
                "the plain file's copy came back"
            );
            let b = t.read(|ed| ed.buffers.by_name("plain.txt")).expect("a buffer");
            t.update(|cx| {
                use crate::option::store::{SetRequest, set_now};
                use crate::option::{OptScope, Source};
                use crate::value::Value;
                let option = cx.editor().reg.options.id("files.encoding").expect("the option");
                let request = SetRequest {
                    option,
                    scope: OptScope::Global,
                    source: Source::Session,
                    value: Some(Value::from("UTF-16LE")),
                };
                set_now(cx, request).expect("set");
                crate::files::context::new_file_meta_of(cx.editor(), b);
            });
            assert_eq!(
                t.read(|ed| ed.buffers.get(b).map(|b| *b.meta())),
                Some(TextMeta::default()),
                "the recovered settings stay though they match the provisional ones"
            );
        });
    }

    #[test]
    fn recovery_counts_settings_chosen_for_a_file_alone() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let (new, saved) = (scratch.0.join("new.txt"), scratch.0.join("saved.txt"));
        std::fs::write(&saved, "saved\n").expect("a file");
        let utf16 = TextMeta {
            encoding: encoding_rs::UTF_16LE,
            bom: true,
            eol: Eol::CrLf,
        };
        let local = tokio::task::LocalSet::new();
        local.block_on(&t.rt, async {
            let cancel = CancelToken::never();
            let new_b = visit::find_noselect(&t.core, &new, &cancel)
                .await
                .expect("a new file");
            let saved_b = visit::find_noselect(&t.core, &saved, &cancel)
                .await
                .expect("a file");
            let captured = t.update(|cx| {
                for b in [new_b, saved_b] {
                    encoding::choose(cx.editor().buffers.get_mut(b).expect("a buffer"), utf16);
                }
                capture(cx.editor())
            });
            let files: Vec<_> = captured.iter().map(|p| (p.file.as_deref(), p.was)).collect();
            assert_eq!(
                files,
                [
                    (Some(new.as_path()), Some("UTF-8")),
                    (Some(saved.as_path()), Some("UTF-8"))
                ]
            );

            let root = t.read(root).expect("a state directory");
            write_session(&root, &captured, SystemTime::now()).expect("written");
            let chosen = TextMeta {
                encoding: encoding_rs::UTF_8,
                bom: true,
                eol: Eol::Lf,
            };
            t.update(|cx| encoding::choose(cx.editor().buffers.get_mut(new_b).expect("a buffer"), chosen));
            assert!(
                !restore_newest(&t.core, &new).await,
                "the newer choice stays, and the copy with it"
            );
            assert_eq!(
                t.read(|ed| ed.buffers.get(new_b).map(|b| *b.meta())),
                Some(chosen)
            );

            // The visit read the bytes but not the metadata.
            t.update(|cx| {
                let b = cx.editor().buffers.get_mut(saved_b).expect("a buffer");
                encoding::choose(b, TextMeta::default());
                b.ext.get_mut::<sync::FileSync>().expect("synced").stat = None;
            });
            assert!(restore_newest(&t.core, &saved).await, "the copy came back");
            assert_eq!(
                t.read(|ed| ed.buffers.get(saved_b).map(|b| *b.meta())),
                Some(utf16),
                "the unsaved settings come back"
            );
        });
    }

    fn core_in(scratch: &Scratch) -> TestCore {
        let t = TestCore::new();
        let dirs = Dirs::under(&scratch.0, "ned-test-recover").expect("isolated directories");
        t.update(|cx| cx.editor().ext.insert(dirs));
        t
    }

    fn insert(t: &TestCore, b: BufferId, text: &str) {
        t.update(|cx| {
            cx.edit(b).expect("the buffer").insert(0, text).expect("typed");
            crate::edit::commit::commit_buffer(cx, b);
        });
    }

    fn text_of(t: &TestCore, b: BufferId) -> String {
        t.read(|ed| {
            let text = ed.buffers.get(b).expect("the buffer").text();
            text.slice(0..text.len()).to_string()
        })
    }

    async fn visited(t: &TestCore, file: &Path) -> BufferId {
        visit::find_noselect(&t.core, file, &CancelToken::never())
            .await
            .expect("visited")
    }

    async fn write(t: &TestCore) -> Option<PathBuf> {
        write_now(&t.core, Duration::from_secs(20), &CancelToken::never())
            .await
            .expect("written")
    }

    #[test]
    fn a_second_crash_before_save_leaves_the_draft_recoverable() {
        let scratch = Scratch::new();
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved").unwrap();
        let first = core_in(&scratch);
        let old = write_session(
            &first.read(root).unwrap(),
            &[pending("notes", &file, "draft")],
            SystemTime::now(),
        )
        .unwrap();
        tokio::task::LocalSet::new().block_on(&first.rt, async {
            assert_eq!(restore_all(&first.core, &old).await, 1);
            assert!(sessions(&first.core).await.is_empty(), "already recovered here");
            assert_eq!(restore_all(&first.core, &old).await, 0);
        });
        drop(first); // No save or orderly shutdown.
        let t = core_in(&scratch);
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            assert_eq!(restore_all(&t.core, &old).await, 1);
            let b = visited(&t, &file).await;
            assert_eq!(text_of(&t, b), "draft");
            insert(&t, b, "another ");
            let new = write(&t).await.unwrap();
            release_on_exit(&t.core).await;
            assert!(!old.exists());
            let found = sessions(&t.core).await;
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].dir, new);
            assert_eq!(
                std::fs::read_to_string(new.join(&found[0].copies[0].name)).unwrap(),
                "another draft"
            );
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "saved");
        });
    }

    #[test]
    fn a_rewritten_copy_cannot_replace_the_buffer_after_review() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved").unwrap();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let b = visited(&t, &file).await;
            insert(&t, b, "new edits + ");
            write_session(
                &t.read(root).unwrap(),
                &[pending("notes", &file, "draft")],
                SystemTime::now(),
            )
            .unwrap();
            let session = sessions(&t.core).await.remove(0);
            let copy = &session.copies[0];
            let path = session.dir.join(&copy.name);
            let cancel = CancelToken::never();
            let (_, reviews) = diffs(&t.core, &session, &cancel).await.unwrap();
            let review = &reviews[0];
            assert!(matches!(review.over, Over::Buffer(id, ..) if id == b));
            let when = std::fs::metadata(&path).unwrap().modified().unwrap();
            std::fs::write(&path, "other").unwrap();
            ned_platform::test_tools::set_modified(&path, when).unwrap();
            let err = restore_checked(
                &t.core,
                None,
                &session,
                copy,
                review.over,
                Some(&review.backup),
                &cancel,
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("changed since the diff"), "{err}");
            assert_eq!(text_of(&t, b), "new edits + saved");
            assert_eq!(std::fs::read_to_string(path).unwrap(), "other");
            assert_eq!(sessions(&t.core).await, [session]);
        });
    }

    #[test]
    fn retiring_a_restored_copy_preserves_a_rewrite_with_the_same_size_and_time() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let dir = write_session(
                &t.read(root).unwrap(),
                &[pending("notes", &file, "draft")],
                SystemTime::now(),
            )
            .unwrap();
            let session = sessions(&t.core).await.remove(0);
            let (_, mut reviewed) = diffs(&t.core, &session, &CancelToken::never()).await.unwrap();
            let copy = dir.join(&session.copies[0].name);
            let when = std::fs::metadata(&copy).unwrap().modified().unwrap();
            assert_eq!(restore_all(&t.core, &dir).await, 1);
            std::fs::write(&copy, "other").unwrap();
            ned_platform::test_tools::set_modified(&copy, when).unwrap();
            assert!(forget(&t.core, reviewed.remove(0).backup).await.is_err());
            release_on_exit(&t.core).await;
            assert_eq!(std::fs::read_to_string(&copy).unwrap(), "other");
        });
    }

    #[test]
    fn a_copy_through_a_symlink_uses_the_open_buffer_and_checks_the_link_again() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("real.txt");
        let alias = scratch.0.join("alias.txt");
        std::fs::write(&file, "saved").unwrap();
        if !ned_platform::test_tools::symlink_or_skip(&file, &alias) {
            return;
        }
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let b = visited(&t, &file).await;
            let copy = pending("alias", &alias, "draft");
            let root = t.read(root).unwrap();
            let dir = write_session(&root, &[copy], SystemTime::now()).unwrap();
            assert_eq!(restore_all(&t.core, &dir).await, 1);
            assert_eq!(text_of(&t, b), "draft");

            write_session(&root, &[pending("alias", &alias, "later")], SystemTime::now()).unwrap();
            let session = sessions(&t.core).await.remove(0);
            let cancel = CancelToken::never();
            let (_, available) = diffs(&t.core, &session, &cancel).await.unwrap();
            let over = available[0].over;
            assert!(matches!(over, Over::Buffer(id, ..) if id == b));
            std::fs::remove_file(&alias).unwrap();
            std::fs::write(&alias, "saved").unwrap();
            assert!(
                restore(&t.core, None, &session, &session.copies[0], over, &cancel)
                    .await
                    .is_err()
            );
            assert_eq!(text_of(&t, b), "draft");
            assert_eq!(sessions(&t.core).await, [session]);
        });
    }

    #[test]
    fn an_earlier_save_cannot_capture_the_restored_text() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved").unwrap();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let b = visited(&t, &file).await;
            insert(&t, b, "to save ");
            let draft = pending("notes", &file, "draft");
            write_session(&t.read(root).unwrap(), &[draft], SystemTime::now()).unwrap();
            let session = sessions(&t.core).await.remove(0);
            let cancel = CancelToken::never();
            let (_, available) = diffs(&t.core, &session, &cancel).await.unwrap();
            let saving = crate::files::save::save_turn(&t.core, b, &cancel).await.unwrap();
            let recover = || {
                restore(
                    &t.core,
                    None,
                    &session,
                    &session.copies[0],
                    available[0].over,
                    &cancel,
                )
            };
            assert!(recover().await.is_err());
            assert_eq!(text_of(&t, b), "to save saved");
            assert_eq!(sessions(&t.core).await.len(), 1);
            drop(saving);
            assert_eq!(recover().await.unwrap(), b);
            assert_eq!(text_of(&t, b), "draft");
        });
    }

    #[test]
    fn a_recovery_question_does_not_reopen_a_buffer_killed_after_the_diff() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved").unwrap();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let b = visited(&t, &file).await;
            write_session(
                &t.read(root).unwrap(),
                &[pending("notes", &file, "draft")],
                SystemTime::now(),
            )
            .unwrap();
            let session = sessions(&t.core).await.remove(0);
            let cancel = CancelToken::never();
            let (_, available) = diffs(&t.core, &session, &cancel).await.unwrap();
            t.update(|cx| cx.editor().kill_buffer(b));
            assert!(
                restore(
                    &t.core,
                    None,
                    &session,
                    &session.copies[0],
                    available[0].over,
                    &cancel
                )
                .await
                .is_err()
            );
            assert!(t.read(|ed| ed.buffers.visiting(&file)).is_none());
            assert_eq!(sessions(&t.core).await, [session]);
        });
    }

    #[test]
    fn an_untitled_draft_is_copied_and_comes_back_as_one() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let (draft, empty) = t.update(|cx| {
                let dir = scratch.0.clone();
                (
                    context::untitled(cx.editor(), dir.clone()),
                    context::untitled(cx.editor(), dir),
                )
            });
            insert(&t, draft, "a draft");
            insert(&t, empty, "x");
            t.update(|cx| {
                cx.edit(empty)
                    .expect("the buffer")
                    .replace(0..1, "")
                    .expect("emptied");
                crate::edit::commit::commit_buffer(cx, empty);
                let utf16 = TextMeta {
                    encoding: encoding_rs::UTF_16LE,
                    bom: true,
                    eol: Eol::CrLf,
                };
                cx.editor()
                    .buffers
                    .get_mut(draft)
                    .expect("the buffer")
                    .set_meta(utf16);
            });
            write(&t).await.expect("the draft is copied");
            let session = sessions(&t.core).await.remove(0);
            assert_eq!(session.copies.len(), 1, "an emptied draft holds nothing to keep");
            assert!(session.label().ends_with(": Untitled"), "{}", session.label());
            t.update(|cx| cx.editor().kill_buffer(draft));
            assert_eq!(restore_all(&t.core, &session.dir).await, 1);
            assert!(session.dir.exists());
            assert!(sessions(&t.core).await.is_empty());
            let dir = write(&t).await.expect("still unsaved");
            let manifest = std::fs::read_to_string(dir.join(MANIFEST)).expect("a manifest");
            let copy = parse_manifest(&manifest).remove(0);
            assert_eq!(
                (copy.file, copy.encoding.as_str(), copy.bom),
                (None, "UTF-16LE", true)
            );
            assert_eq!(copy.line_break, "\r\n");
            assert_eq!(
                std::fs::read_to_string(dir.join(copy.name)).expect("the copy"),
                "a draft"
            );
        });
    }

    #[test]
    fn a_restarted_server_takes_only_its_predecessors_copies() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("new.rs");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let root = t.read(root).expect("a state directory");
            let then = SystemTime::now() - Duration::from_secs(60);
            let mine = write_session(&root, &[pending("new.rs", &file, "mine\n")], then).expect("written");
            let other = pending("new.rs", &file, "another server's\n");
            let other = write_session(&root, &[other], SystemTime::now()).expect("written");
            t.update(|cx| cx.editor().ext.insert(Predecessor(None)));
            assert!(!restore_newest(&t.core, &file).await, "it left none");
            t.update(|cx| cx.editor().ext.insert(Predecessor(Some(mine))));
            assert!(restore_newest(&t.core, &file).await);
            let b = visited(&t, &file).await;
            assert_eq!(text_of(&t, b), "mine\n");
            assert_eq!(sessions(&t.core).await[0].dir, other, "the other's copy stays");
        });
    }

    #[test]
    fn recovery_keeps_the_encoding_even_when_utf8_also_decodes_the_file() {
        for (encoding, original, draft, saved) in [
            (encoding_rs::UTF_16LE, &b"A\0"[..], "B", &b"B\0A\0"[..]),
            (encoding_rs::WINDOWS_1252, &b"A"[..], "é", &b"\xe9A"[..]),
            (
                encoding_rs::UTF_8,
                &b"a\r\nb\r\nc\n"[..],
                "x",
                &b"xa\r\nb\r\nc\n"[..],
            ),
        ] {
            let scratch = Scratch::new();
            let t = core_in(&scratch);
            let file = scratch.0.join("notes.txt");
            std::fs::write(&file, original).unwrap();
            tokio::task::LocalSet::new().block_on(&t.rt, async {
                let cancel = CancelToken::never();
                let b = visited(&t, &file).await;
                revert::reopen(&t.core, b, encoding, &cancel).await.unwrap();
                insert(&t, b, draft);
                let dir = write(&t).await.unwrap();
                assert!(sessions(&t.core).await[0].copies[0].was.is_none());
                t.update(|cx| cx.editor().kill_buffer(b));
                assert_eq!(restore_all(&t.core, &dir).await, 1);
                let b = visited(&t, &file).await;
                t.read(|ed| {
                    let meta = ed.buffers.get(b).unwrap().meta();
                    assert_eq!(meta.encoding, encoding);
                    assert!(!meta.bom);
                });
                crate::files::save::save(&t.core, b, &cancel).await.unwrap();
                assert_eq!(std::fs::read(&file).unwrap(), saved);
            });
        }
    }

    #[test]
    fn recovery_keeps_a_cr_conversion_and_an_unconverted_mix_distinct() {
        for (convert, expected) in [(true, "xa\rb\rc\rd\r"), (false, "xa\rb\rc\rd\n")] {
            let scratch = Scratch::new();
            let t = core_in(&scratch);
            let file = scratch.0.join("progress.log");
            std::fs::write(&file, "a\rb\rc\rd\n").unwrap();
            tokio::task::LocalSet::new().block_on(&t.rt, async {
                let cancel = CancelToken::never();
                let b = visited(&t, &file).await;
                if convert {
                    encoding::set_encoding(&t.core, b, "CR", &cancel).await.unwrap();
                }
                insert(&t, b, "x");
                let dir = write(&t).await.unwrap();
                t.update(|cx| cx.editor().kill_buffer(b));
                assert_eq!(restore_all(&t.core, &dir).await, 1);
                let b = visited(&t, &file).await;
                assert_eq!(t.read(|ed| ed.buffers.get(b).unwrap().meta().eol), Eol::Cr);
                crate::files::save::save(&t.core, b, &cancel).await.unwrap();
                assert_eq!(std::fs::read(&file).unwrap(), expected.as_bytes());
            });
        }
    }

    #[test]
    fn a_failed_reopen_leaves_the_utf8_visit_and_the_copy_alone() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, b"A").unwrap();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let draft = Pending {
                encoding: "UTF-16LE",
                ..pending("notes.txt", &file, "draft")
            };
            let dir = write_session(&t.read(root).unwrap(), &[draft], SystemTime::now()).unwrap();
            assert_eq!(restore_all(&t.core, &dir).await, 0);
            let b = visited(&t, &file).await;
            assert_eq!(text_of(&t, b), "A");
            assert_eq!(
                t.read(|ed| *ed.buffers.get(b).unwrap().meta()),
                TextMeta::default()
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("01-notes.txt")).unwrap(),
                "draft"
            );
        });
    }

    #[test]
    fn a_diff_answer_covers_the_buffers_text_settings_too() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved").unwrap();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let cancel = CancelToken::never();
            let b = visited(&t, &file).await;
            let copy = Pending {
                was: Some("UTF-8"),
                encoding: "UTF-16LE",
                ..pending("notes.txt", &file, "draft")
            };
            write_session(&t.read(root).unwrap(), &[copy], SystemTime::now()).unwrap();
            let session = sessions(&t.core).await.remove(0);
            let version = t.read(|ed| ed.buffers.get(b).unwrap().version());
            for choice in ["windows-1252", "UTF-8", "UTF-8 with BOM", "CRLF"] {
                let (_, over) = diffs(&t.core, &session, &cancel).await.unwrap();
                encoding::set_encoding(&t.core, b, choice, &cancel).await.unwrap();
                let chosen = t.read(|ed| *ed.buffers.get(b).unwrap().meta());
                let err = restore(&t.core, None, &session, &session.copies[0], over[0].over, &cancel)
                    .await
                    .expect_err("another choice since the diff");
                assert!(matches!(err, CmdError::User(_)));
                t.read(|ed| {
                    let buffer = ed.buffers.get(b).unwrap();
                    assert_eq!(buffer.version(), version);
                    assert_eq!(*buffer.meta(), chosen);
                });
                assert_eq!(text_of(&t, b), "saved");
                assert_eq!(sessions(&t.core).await.len(), 1);
            }
        });
    }

    #[test]
    fn a_draft_whose_file_no_longer_decodes_stays_a_copy() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("latin.txt");
        std::fs::write(&file, b"caf\xe9\n").expect("a file");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let root = t.read(root).expect("a state directory");
            let dir = write_session(&root, &[pending("latin.txt", &file, "mine\n")], SystemTime::now())
                .expect("written");
            assert_eq!(
                restore_all(&t.core, &dir).await,
                0,
                "raw bytes cannot hold the draft"
            );
            let b = visited(&t, &file).await;
            assert_eq!(text_of(&t, b), "caf\\351\n");
            assert_eq!(sessions(&t.core).await.len(), 1);
        });
    }

    #[test]
    fn a_draft_of_a_deleted_file_comes_back() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved\n").expect("a file");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let root = t.read(root).expect("a state directory");
            let copy = pending("notes.txt", &file, "mine\n");
            let dir = write_session(&root, &[copy], SystemTime::now()).expect("written");
            std::fs::remove_file(&file).expect("deleted");
            assert_eq!(restore_all(&t.core, &dir).await, 1, "no newer text to lose");
            let b = visited(&t, &file).await;
            assert_eq!(text_of(&t, b), "mine\n");
        });
    }

    #[test]
    fn a_restore_reads_the_file_the_open_buffer_is_older_than() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved\n").expect("a file");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let root = t.read(root).expect("a state directory");
            let copy = pending("notes.txt", &file, "mine\n");
            let dir = write_session(&root, &[copy], SystemTime::now()).expect("written");
            // The watcher has not yet reported the external write.
            let b = visited(&t, &file).await;
            std::fs::write(&file, "theirs\n").expect("changed");
            assert_eq!(restore_all(&t.core, &dir).await, 0);
            assert_eq!(text_of(&t, b), "theirs\n", "the visit refreshed the clean buffer");
            let session = sessions(&t.core).await.remove(0);
            let over = Over::File(session.copies[0].disk);
            let never = CancelToken::never();
            let refused = restore(&t.core, None, &session, &session.copies[0], over, &never).await;
            assert!(matches!(refused, Err(CmdError::User(_))));
            std::fs::remove_file(&file).expect("removed");
            std::fs::create_dir(&file).expect("a directory in its place");
            assert_eq!(restore_all(&t.core, &dir).await, 0);
            assert_eq!(text_of(&t, b), "theirs\n");
            assert_eq!(sessions(&t.core).await, [session], "the copy waits");
            std::fs::remove_dir(&file).expect("removed");
            std::fs::write(&file, "saved\n").expect("as it was");
            assert_eq!(restore_all(&t.core, &dir).await, 1);
            assert_eq!(text_of(&t, b), "mine\n");
        });
    }

    #[test]
    fn unsaved_documents_count_edits_still_open_and_settings() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved\n").expect("a file");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let b = visited(&t, &file).await;
            t.update(|cx| {
                assert!(keep_all_unsaved(cx.editor()).is_empty());
                cx.edit(b).expect("the buffer").insert(0, "mine ").expect("typed");
                let typed = keep_all_unsaved(cx.editor());
                assert_eq!(typed.len(), 1, "a command that typed and then ends ned");
                let bom = TextMeta {
                    bom: true,
                    ..TextMeta::default()
                };
                encoding::choose(cx.editor().buffers.get_mut(b).expect("the buffer"), bom);
                let chosen = keep_all_unsaved(cx.editor());
                assert_ne!(chosen, typed, "a copy of the one does not cover the other");
                assert_eq!(chosen[0].file.as_deref(), Some(file.as_path()));
            });
        });
    }

    #[test]
    fn a_copy_of_a_buffer_in_conflict_is_not_restored_unasked() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved\n").expect("a file");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let b = visited(&t, &file).await;
            insert(&t, b, "mine ");
            std::fs::write(&file, "theirs, longer\n").expect("changed");
            assert_eq!(
                sync::check(&t.core, b).await.expect("checked"),
                sync::Checked::Conflict
            );
            let dir = write(&t).await.expect("a session");
            t.update(|cx| cx.editor().kill_buffer(b));
            assert_eq!(
                restore_all(&t.core, &dir).await,
                0,
                "the change was never settled"
            );
            let b = visited(&t, &file).await;
            assert_eq!(text_of(&t, b), "theirs, longer\n");
            assert_eq!(sessions(&t.core).await.len(), 1);
        });
    }

    #[test]
    fn a_restore_leaves_an_ending_editor_and_its_copy_alone() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("notes.txt");
        std::fs::write(&file, "saved\n").expect("a file");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let b = visited(&t, &file).await;
            insert(&t, b, "mine ");
            let dir = write(&t).await.expect("a session");
            t.update(|cx| {
                cx.editor().kill_buffer(b);
                cx.editor().set_phase(ned_display::CorePhase::Exiting);
            });
            assert_eq!(restore_all(&t.core, &dir).await, 0);
            assert_eq!(sessions(&t.core).await.len(), 1);
        });
    }

    #[test]
    fn a_removed_copy_leaves_every_other_file_of_its_session() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let root = t.read(root).expect("a state directory");
            let listed = pending("a", &scratch.0.join("a"), "first\n");
            let dir = write_session(&root, &[listed], SystemTime::now()).expect("written");
            std::fs::write(dir.join("02-b"), "second\n").expect("a file its MANIFEST does not name");
            let session = sessions(&t.core).await.remove(0);
            let (_, mut available) = diffs(&t.core, &session, &CancelToken::never()).await.unwrap();
            forget(&t.core, available.remove(0).backup)
                .await
                .expect("forgotten");
            assert_eq!(
                std::fs::read_to_string(dir.join("02-b")).expect("the other copy"),
                "second\n"
            );
        });
    }

    #[test]
    fn copies_removed_at_the_same_time_all_go() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let root = t.read(root).expect("a state directory");
            let both = ["a", "b"].map(|name| pending(name, &scratch.0.join(name), name));
            let dir = write_session(&root, &both, SystemTime::now()).expect("written");
            let session = sessions(&t.core).await.remove(0);
            let (_, mut available) = diffs(&t.core, &session, &CancelToken::never()).await.unwrap();
            let (a, b) = futures_util::join!(
                forget(&t.core, available.remove(0).backup),
                forget(&t.core, available.remove(0).backup)
            );
            a.and(b).expect("forgotten");
            assert!(sessions(&t.core).await.is_empty());
            assert!(!dir.exists());
        });
    }

    #[test]
    fn a_draft_of_a_file_that_opens_raw_comes_back_editable() {
        let scratch = Scratch::new();
        let t = core_in(&scratch);
        let file = scratch.0.join("latin.txt");
        std::fs::write(&file, b"caf\xe9\n").expect("a file");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let cancel = CancelToken::never();
            let b = visited(&t, &file).await;
            encoding::set_encoding(&t.core, b, "windows-1252", &cancel)
                .await
                .expect("reopened");
            insert(&t, b, "un ");
            let dir = write(&t).await.expect("a session");
            t.update(|cx| cx.editor().kill_buffer(b));
            assert_eq!(restore_all(&t.core, &dir).await, 1);
            let b = visited(&t, &file).await;
            assert_eq!(text_of(&t, b), "un café\n");
            // The bytes on disk are invalid in the encoding chosen for the next save.
            encoding::set_encoding(&t.core, b, "UTF-8", &cancel)
                .await
                .expect("chosen");
            let dir = write(&t).await.expect("a session");
            t.update(|cx| cx.editor().kill_buffer(b));
            assert_eq!(restore_all(&t.core, &dir).await, 1);
            let b = visited(&t, &file).await;
            assert_eq!(text_of(&t, b), "un café\n");
            crate::files::save::save(&t.core, b, &cancel)
                .await
                .expect("saved");
            assert_eq!(std::fs::read_to_string(&file).expect("the file"), "un café\n");
        });
    }

    #[test]
    fn a_pending_edit_that_deleted_all_the_text_still_has_a_copy() {
        let t = TestCore::new();
        let captured = t.update(|cx| {
            let ed = cx.editor();
            let side = ed.create_buffer(BufferSpec::scratch("side"));
            crate::buffer::lifecycle::unsaved_copy(
                ed,
                side,
                Version::ZERO,
                BufferSpec::new("a.txt (not staged)", BufferKind::File),
            );
            capture(ed)
        });
        assert_eq!(captured.len(), 1);
        assert!(captured[0].text.is_empty());
        assert!(captured[0].file.is_none());
    }
}
