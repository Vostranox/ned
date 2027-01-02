// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A visit starts with a read-only buffer that may merge into an existing one.
//! Activate the mode as the first text arrives so queued keys use the right bindings.
//! Streamed buffers stay `LOADING` until the last part arrives, even for edits that bypass read-only.
//! During streaming, mode setup can defer edits until `file.visited`.

pub mod moves;

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::{self, Either, LocalBoxFuture, join, join3};
use ned_base::{BufferId, CancelToken, ErrorKind, Kinded, ModeId, Payload, Prio, ViewId};
use ned_platform::fs::{Bytes, FileId, FileKind, Stat, Vfs};
use ned_platform::path::Style;
use ned_store::schema::recent::{RecentFiles, RecentRecord};
use ned_text::{Assoc, ChangeSet, Text, TextMeta};
use smallvec::SmallVec;
use tokio::sync::watch;
use xxhash_rust::xxh3::{Xxh3Default, xxh3_128};

use super::encoding::{DecodeError, FileForm, decode, is_utf8_or_unmarked, raw_view, utf8_prefix};
use super::marks;
use super::sync::{self, FileSync, Synced};
use super::{FileBinding, context, io_reason};
use crate::buffer::lifecycle::PLAIN;
use crate::buffer::name::{self, NameBase};
use crate::buffer::{Buffer, BufferFlags, BufferKind, BufferSpec};
use crate::command::args::cancellable;
use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::edit::commit::BufferChange;
use crate::edit::open_tx::Origin;
use crate::edit_session::CancelOnDrop;
use crate::editor::Editor;
use crate::event::kinds::EventKind;
use crate::mode::{activate, detect};
use crate::option::opt;
use crate::project::root::normalize;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::{CoreSender, TaskScope};
use crate::value::{Handle, Value};

crate::declare_options! {
    /// Regular expressions of the files the recent files leave out.
    pub RECENT_EXCLUDE: Vec<Arc<str>> = "recent_files.exclude", default vec![Arc::from("^/tmp/")],
        scopes GLOBAL, flags SAFE | PERSIST,
        type crate::option::OptType::List(Box::new(crate::option::OptType::Regex)), apply exclusions;
}

/// Emits `{ buffer, path }` on success.
pub const VISITED: &str = "file.visited";

/// Emits `{ buffer, old, new }` after the binding moves so language servers can follow.
pub const RENAMED: &str = "file.renamed";

/// The visitor for directories and files listed as directories, such as archives.
pub trait DirVisitor {
    fn lists(&self, _path: &Path, _len: u64) -> bool {
        false
    }

    /// Return [`ErrorKind::Unsupported`] to fall back to an ordinary file visit.
    fn visit_file(
        &self,
        core: AsyncCx,
        file: PathBuf,
        view: Option<ViewId>,
    ) -> LocalBoxFuture<'static, Result<BufferId, CmdError>> {
        let _ = (core, view);
        let message = format!("{} is listed by no reader", shown(&file));
        Box::pin(async move { Err(CmdError::failed(ErrorKind::Unsupported, &message)) })
    }

    /// Finish listing before returning so queued keys reach the listing.
    /// On failure undo only this visit. Leave a window alone if it has switched buffers.
    fn visit(
        &self,
        core: AsyncCx,
        dir: PathBuf,
        view: Option<ViewId>,
        cancel: CancelToken,
    ) -> LocalBoxFuture<'static, Result<BufferId, CmdError>>;
}

/// Relative file prompts must stay on the same host, even during the initial stat.
pub(crate) fn visit_dir(path: &Path) -> PathBuf {
    ned_platform::fs::ssh::parent(path).unwrap_or_else(|| path.to_path_buf())
}

/// A jump's fallback for an extensionless file that no detection rule recognizes.
/// Only a new buffer consumes the hint, on first activation.
#[derive(Clone, Copy, Debug)]
pub struct ExtensionlessMode(pub ModeId);

/// Returns the buffer and whether the caller must start its load.
pub fn visit(cx: &mut Cx<'_>, path: &Path) -> (BufferId, bool) {
    visit_with_mode(cx, path, None)
}

pub(crate) fn visit_with_mode(
    cx: &mut Cx<'_>,
    path: &Path,
    hint: Option<ExtensionlessMode>,
) -> (BufferId, bool) {
    let ed = cx.editor();
    if let Some(existing) = ed.buffers.visiting(path) {
        crate::project::root::revisit(cx, existing);
        return (existing, false);
    }
    let name = name::file_name(path);
    let buffer = ed.create_buffer(
        BufferSpec::new(&name, BufferKind::File)
            .in_dir(visit_dir(path))
            .with_flags(BufferFlags::LOADING),
    );
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.file = Some(FileBinding {
            path: path.to_path_buf(),
            ..FileBinding::default()
        });
        b.ext.insert(Loading {
            signal: watch::channel(LoadState::Finding).0,
            stop: CancelOnDrop(CancelToken::detached()),
            windows: SmallVec::new(),
        });
        if let Some(hint) = hint
            && path.extension().is_none()
        {
            b.ext.insert(hint);
        }
    }
    ed.buffers.name_from_path(buffer, &name, path);
    crate::session::restore::stand_in_file(ed, buffer, path);
    ed.queue_event(EventKind::BufferCreated, Some(buffer), Vec::new());
    (buffer, true)
}

/// Only the window still showing the opening notice may select the result.
pub async fn find(
    core: &AsyncCx,
    view: ViewId,
    path: &Path,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    find_shown(core, view, path, cancel)
        .await
        .map(|(buffer, ..)| buffer)
}

pub async fn find_shown(
    core: &AsyncCx,
    view: ViewId,
    path: &Path,
    cancel: &CancelToken,
) -> Result<(BufferId, ViewId), CmdError> {
    find_with_quit(core, view, path, VisitPath::Literal(Load::Merge), None, cancel)
        .await
        .map(|(b, v, _)| (b, v))
}

/// Whether the caller owns the resulting buffer is only known after identity merging.
pub(crate) async fn find_shown_owned(
    core: &AsyncCx,
    view: ViewId,
    path: &Path,
    cancel: &CancelToken,
) -> Result<(BufferId, ViewId, bool), CmdError> {
    let target = VisitPath::Literal(Load::Edit);
    find_with_quit(core, view, path, target, None, cancel).await
}

/// Visits a file name entered by the user, including a trailing line, column or line range.
/// A location is shown only once it can be placed in the loaded text.
pub async fn find_named(
    core: &AsyncCx,
    view: ViewId,
    name: &Path,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    find_named_with_mode(core, view, name, None, cancel).await
}

pub async fn find_named_with_mode(
    core: &AsyncCx,
    view: ViewId,
    name: &Path,
    hint: Option<ExtensionlessMode>,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    let target = if name.to_str().and_then(ned_base::FileLocation::split).is_some() {
        VisitPath::WithLocation
    } else {
        VisitPath::Literal(Load::Merge)
    };
    find_with_quit(core, view, name, target, hint, cancel)
        .await
        .map(|(buffer, ..)| buffer)
}

/// Visits the existing file chosen in a picker. Its name is literal even when it ends in a location.
pub async fn find_at(
    core: &AsyncCx,
    view: ViewId,
    path: &Path,
    location: Option<ned_base::FileLocation>,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    find_with_quit(core, view, path, VisitPath::Picked(location), None, cancel)
        .await
        .map(|(buffer, ..)| buffer)
}

/// Keep the session recipe in charge of the read while the window owns the pending jump.
pub async fn find_restored_at(
    core: &AsyncCx,
    view: ViewId,
    holder: BufferId,
    location: ned_base::FileLocation,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    cancel.check()?;
    let path = core
        .read(|r| {
            let entry = crate::session::restore::placeholder_entry(r.editor(), holder)?;
            crate::session::recipe::recorded_file(&entry.data)
        })?
        .ok_or(CmdError::Cancelled)?;
    let target = VisitPath::Restored(holder, location);
    find_with_quit(core, view, &path, target, None, cancel)
        .await
        .map(|(buffer, ..)| buffer)
}

/// A picker has separated the position. A restored file also has a recipe that owns its read.
enum VisitPath {
    Literal(Load),
    WithLocation,
    Picked(Option<ned_base::FileLocation>),
    Restored(BufferId, ned_base::FileLocation),
}

async fn find_with_quit(
    core: &AsyncCx,
    view: ViewId,
    path: &Path,
    target: VisitPath,
    hint: Option<ExtensionlessMode>,
    cancel: &CancelToken,
) -> Result<(BufferId, ViewId, bool), CmdError> {
    // The input gate may detach the invocation while the opening buffer still offers a quit key.
    let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
    let stop = cancel.child();
    let visit = std::pin::pin!(find_in_window(core, view, path, target, hint, &stop));
    match future::select(std::pin::pin!(quit.cancelled()), visit).await {
        Either::Left(((), pending)) => {
            stop.cancel();
            pending.await
        }
        Either::Right((result, _)) => result,
    }
}

async fn find_in_window(
    core: &AsyncCx,
    view: ViewId,
    path: &Path,
    target: VisitPath,
    hint: Option<ExtensionlessMode>,
    cancel: &CancelToken,
) -> Result<(BufferId, ViewId, bool), CmdError> {
    let path = &*ned_platform::fs::ssh::as_remote(path);
    let mut opening = core.update(|cx| OpeningVisit::start(cx, view, path))??;
    // Keep the opening notice in the window until Git's message template is loaded.
    if matches!(target, VisitPath::Literal(Load::Edit)) && crate::edit_session::git_text(path) {
        let loaded = find_unshown_for_edit(core, path, cancel).await;
        return core.update(|cx| {
            let view = opening.finish(cx, loaded.as_ref().ok().map(|&(b, _)| b));
            let (buffer, created) = loaded?;
            if view.is_err() && created {
                close_unused(cx.editor(), buffer);
            }
            Ok((buffer, view?, created))
        })?;
    }
    let VisitPath::Literal(load) = target else {
        let _activity = crate::redisplay::modeline::RunningActivity::begin(
            core,
            "file.find",
            format!("Opening {}", shown(path)),
        )?;
        let loaded = async {
            if let VisitPath::Restored(holder, location) = target {
                let load = crate::session::restore::materialize(core, holder);
                let buffer = cancellable(cancel, load).await??;
                cancel.check()?;
                return Ok((buffer, Some(location), false));
            }
            let (path, location) = match target {
                VisitPath::Picked(location) => (path, location),
                _ => super::location::resolve(core, path, cancel).await?,
            };
            let (buffer, created) = find_unshown(core, path, cancel, Load::Existing, hint).await?;
            cancel.check()?;
            Ok::<_, CmdError>((buffer, location, created))
        }
        .await;
        return core.update(|cx| {
            let target = loaded.as_ref().ok().map(|&(buffer, ..)| buffer);
            let view = opening.finish(cx, target)?;
            let (buffer, location, created) = loaded?;
            if let Some(location) = location {
                super::location::apply(location, cx.editor(), view, buffer);
            }
            Ok((buffer, view, created))
        })?;
    };
    let kind = found(core, path, cancel).await;
    let kind = match kind {
        Ok(Found::Listed(file)) => match cancellable(cancel, list_file(core, file, None))
            .await
            .and_then(|r| r)
        {
            Ok(listed) => {
                let view = core.update(|cx| opening.finish(cx, Some(listed)))??;
                return Ok((listed, view, false));
            }
            Err(CmdError::Failed {
                kind: ErrorKind::Unsupported,
                ..
            }) => Ok(Found::File),
            Err(err) => Err(err),
        },
        kind => kind,
    };
    match kind {
        Ok(Found::Dir(dir)) => {
            let view = core.update(|cx| opening.finish(cx, None))??;
            let buffer = list_dir(core, dir, Some(view), cancel).await?;
            return Ok((buffer, view, false));
        }
        Err(err) => {
            core.update(|cx| opening.finish(cx, None))??;
            return Err(err);
        }
        Ok(_) => recheck_alias(core, path, cancel).await?,
    }
    let (created, view, destination, mut ticket) = core.update(|cx| {
        let (temporary, view) = opening.take(cx)?;
        let (buffer, created) = visit_with_mode(cx, path, hint);
        let ed = cx.editor();
        opening.replace(ed, temporary, view, buffer);
        let destination = ed
            .buffers
            .get_mut(buffer)
            .and_then(|b| b.ext.get_mut::<Loading>())
            .map(|loading| loading.track(view));
        Ok::<_, CmdError>((created, view, destination, LoadTicket::of(ed, buffer)))
    })??;
    let buffer = ticket.buffer;
    if created {
        let shown = destination.clone().map(|view| (view, opening.origin.clone()));
        load_new(core, &mut ticket, shown, load, cancel).await?;
    }
    let id = ticket.wait(true, cancel).await?;
    let owned = created && id == buffer;
    // A plain visit can check later. Position jumps need fresh text before placing the cursor.
    if !owned && load != Load::Edit {
        core.update(|cx| sync::requeue(cx, id))?;
    }
    Ok((id, destination.map_or(view, |v| v.get()), owned))
}

/// The buffer a failed visit in this window should return to, even after two overlapping visits.
#[derive(Clone)]
struct Opening {
    view: ViewId,
    previous: BufferId,
    top: ned_layout::Top,
    inherited_dir: Option<PathBuf>,
}

/// Only an explicit window move redirects a pending file visit.
pub(crate) fn move_opening(ed: &mut Editor, buffer: BufferId, from: ViewId, to: ViewId) {
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    if let Some(opening) = b.ext.get_mut::<Opening>()
        && opening.view == from
    {
        opening.view = to;
    }
    if let Some(loading) = b.ext.get::<Loading>() {
        for window in &loading.windows {
            if window.get() == from {
                window.set(to);
            }
        }
    }
}

fn destination(ed: &Editor, buffer: BufferId) -> Option<ViewId> {
    Some(ed.buffers.get(buffer)?.ext.get::<Opening>()?.view)
}

struct OpeningVisit {
    core: CoreSender,
    buffer: Option<BufferId>,
    origin: Opening,
    saved: Option<Box<crate::view::config::WindowRecord>>,
}

impl OpeningVisit {
    fn start(cx: &mut Cx<'_>, view: ViewId, path: &Path) -> Result<Self, CmdError> {
        let core = cx.services().core.clone();
        let ed = cx.editor();
        let mut view = crate::prompt::launch::origin_window(ed, view).ok_or(CmdError::Cancelled)?;
        if let Some(main) = crate::view::side::kept(ed, view) {
            let _ = crate::view::ops::select(ed, main);
            view = main;
        }
        let window = ed.views.get(view).ok_or(CmdError::Cancelled)?;
        let origin = ed
            .buffers
            .get(window.buffer)
            .and_then(|b| b.ext.get::<Opening>())
            .cloned()
            .unwrap_or_else(|| Opening {
                view,
                previous: window.buffer,
                top: window.layout.top(),
                inherited_dir: window.inherited_dir.clone(),
            });
        let previous = origin.previous;
        // The visit can retire a placeholder while its window shows the opening notice.
        let saved = ed
            .buffers
            .get(previous)
            .filter(|b| crate::session::restore::placeholder_file(b) == Some(path))
            .and_then(|b| crate::session::restore::saved_position(b, view))
            .map(|record| Box::new(record.clone()));
        let name = format!("Opening {}", shown(path));
        let notice = format!("{name}  (\\[keyboard.quit_dwim] to stop)");
        let text = crate::keymap::describe::KeyNames::here(ed).substitute(&notice);
        let buffer = ed.create_buffer(
            BufferSpec::new(&name, BufferKind::Special)
                .internal("opening")
                .in_dir(visit_dir(path))
                .with_text(Text::from(text.as_ref()))
                .with_flags(BufferFlags::LOADING),
        );
        if let Some(b) = ed.buffers.get_mut(buffer) {
            b.ext.insert(Opening {
                view,
                ..origin.clone()
            });
        }
        ed.show_buffer(view, buffer);
        Ok(Self {
            core,
            buffer: Some(buffer),
            origin,
            saved,
        })
    }

    fn take(&mut self, cx: &mut Cx<'_>) -> Result<(BufferId, ViewId), CmdError> {
        let buffer = self.buffer.take().ok_or(CmdError::Cancelled)?;
        let view = destination(cx.editor(), buffer).ok_or(CmdError::Cancelled)?;
        if cx.editor().views.get(view).is_none_or(|v| v.buffer != buffer) {
            cx.editor().kill_buffer(buffer);
            return Err(CmdError::Cancelled);
        }
        Ok((buffer, view))
    }

    fn finish(&mut self, cx: &mut Cx<'_>, target: Option<BufferId>) -> Result<ViewId, CmdError> {
        let (buffer, view) = self.take(cx)?;
        match target {
            Some(target) => self.replace(cx.editor(), buffer, view, target),
            None => abandon(cx, buffer, view, &self.origin),
        }
        Ok(view)
    }

    fn replace(&self, ed: &mut Editor, temporary: BufferId, view: ViewId, buffer: BufferId) {
        leave_window(ed, temporary, view, buffer, &self.origin);
        if let Some(saved) = self.saved.as_deref()
            && crate::session::restore::live(ed, self.origin.previous) == Some(buffer)
            && let Some(window) = ed.views.get(view).filter(|v| v.buffer == buffer)
        {
            crate::view::config::restore_position(ed, view, saved, window.role);
        }
        crate::server::visit_resolved(ed, &[view], temporary, buffer);
        ed.kill_buffer(temporary);
    }
}

impl Drop for OpeningVisit {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer.take() {
            let origin = self.origin.clone();
            self.core.apply("abandon file visit", move |cx| {
                if let Some(view) = destination(cx.editor(), buffer) {
                    abandon(cx, buffer, view, &origin);
                }
            });
        }
    }
}

fn abandon(cx: &mut Cx<'_>, buffer: BufferId, view: ViewId, origin: &Opening) {
    let ed = cx.editor();
    leave_window(ed, buffer, view, origin.previous, origin);
    ed.kill_buffer(buffer);
}

fn leave_window(ed: &mut Editor, buffer: BufferId, view: ViewId, target: BufferId, origin: &Opening) {
    let showing = ed.views.get(view).is_some_and(|v| v.buffer == buffer);
    if showing && target != buffer && ed.buffers.get(target).is_some() {
        ed.show_buffer(view, target);
        if origin.previous == target
            && let Some(window) = ed.views.get_mut(view).filter(|v| v.buffer == target)
        {
            window.layout.set_top(origin.top);
            window.inherited_dir.clone_from(&origin.inherited_dir);
        }
    }
}

/// Waits for the load or a fresh disk check, following any merge to the surviving buffer.
pub async fn find_noselect(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<BufferId, CmdError> {
    find_noselect_with_mode(core, path, None, cancel).await
}

pub async fn find_noselect_with_mode(
    core: &AsyncCx,
    path: &Path,
    hint: Option<ExtensionlessMode>,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    find_unshown(core, path, cancel, Load::Merge, hint)
        .await
        .map(|(b, _)| b)
}

/// Like [`find_noselect`], but never start a new file or create parent directories.
pub async fn find_existing(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<BufferId, CmdError> {
    find_existing_with_mode(core, path, None, cancel).await
}

pub async fn find_existing_with_mode(
    core: &AsyncCx,
    path: &Path,
    hint: Option<ExtensionlessMode>,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    find_unshown(core, path, cancel, Load::Existing, hint)
        .await
        .map(|(b, _)| b)
}

/// Only a caller that created the surviving buffer (`true`) may kill it.
pub async fn find_unshown_owned(
    core: &AsyncCx,
    path: &Path,
    cancel: &CancelToken,
) -> Result<(BufferId, bool), CmdError> {
    find_unshown(core, path, cancel, Load::Merge, None).await
}

pub fn close_unused(ed: &mut Editor, buffer: BufferId) {
    ed.flush(buffer);
    if ed
        .buffers
        .get(buffer)
        .is_some_and(|b| !b.unsaved_file() && b.open_tx().is_none_or(|tx| tx.is_empty()))
        && ed.view_showing(buffer).is_none()
    {
        ed.kill_buffer(buffer);
    }
}

/// Only an edit session may treat the diff in a Git message as a disposable preview.
pub(crate) async fn find_unshown_for_edit(
    core: &AsyncCx,
    path: &Path,
    cancel: &CancelToken,
) -> Result<(BufferId, bool), CmdError> {
    find_unshown(core, path, cancel, Load::Edit, None).await
}

async fn find_unshown(
    core: &AsyncCx,
    path: &Path,
    cancel: &CancelToken,
    load: Load,
    hint: Option<ExtensionlessMode>,
) -> Result<(BufferId, bool), CmdError> {
    let path = &*ned_platform::fs::ssh::as_remote(path);
    if let Some(listed) = listing(core, path, None, cancel, load == Load::Existing).await? {
        return Ok((listed, false));
    }
    recheck_alias(core, path, cancel).await?;
    let (created, mut ticket) = core.update(|cx| {
        let (buffer, created) = visit_with_mode(cx, path, hint);
        (created, LoadTicket::of(cx.editor(), buffer))
    })?;
    let buffer = ticket.buffer;
    if created {
        load_new(core, &mut ticket, None, load, cancel).await?;
    }
    let id = if load == Load::Edit {
        ticket.wait(true, cancel).await?
    } else {
        ticket.ready(core, path, created, cancel).await?
    };
    Ok((id, created && id == buffer))
}

/// Either name may be a link that changed during the wait.
async fn still_aliases(vfs: &dyn Vfs, path: &Path, bound: &Path) -> bool {
    let (one, two) = join(vfs.stat(path), vfs.stat(bound)).await;
    let (Ok(one), Ok(two)) = (one, two) else {
        return false;
    };
    if let (Some(a), Some(b)) = (one.id, two.id) {
        return a == b;
    }
    let (one, two) = join(vfs.canonicalize(path), vfs.canonicalize(bound)).await;
    matches!((one, two), (Ok(a), Ok(b)) if a == b)
}

/// A disk check or a question can outlive the binding it checked, for example during Save As.
pub(crate) async fn check_binding(
    core: &AsyncCx,
    buffer: BufferId,
    bound: &Path,
    requested: &Path,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    if requested != bound
        && !cancellable(cancel, still_aliases(&*core.services().vfs, requested, bound)).await?
    {
        return Err(CmdError::Cancelled);
    }
    cancel.check()?;
    if !core.read(|r| bound_path(r.editor(), buffer) == Some(bound))? {
        return Err(CmdError::Cancelled);
    }
    Ok(())
}

/// A cached alias can outlive a symlink change. Recheck before reusing its buffer.
pub async fn recheck_alias(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<(), CmdError> {
    let alias = core.read(|r| {
        let ed = r.editor();
        let buffer = ed.buffers.visiting(path)?;
        let bound = bound_path(ed, buffer)?;
        (bound != path).then(|| (buffer, bound.to_owned()))
    })?;
    if let Some((buffer, bound)) = alias {
        wait_loaded(core, buffer, cancel).await?;
        let checked = cancellable(cancel, sync::check(core, buffer)).await??;
        // A check deferred by a save or unable to stat the link did not verify its target.
        let unchecked = matches!(checked, sync::Checked::Unverified | sync::Checked::ReadDenied)
            || core.read(|r| sync::state(r.editor(), buffer).is_none_or(|s| s.saving > 0))?;
        check_binding(
            core,
            buffer,
            &bound,
            if unchecked { path } else { &bound },
            cancel,
        )
        .await?;
    }
    Ok(())
}

/// If the first caller leaves, keep the read running for anyone who joined it.
struct NewVisit<'a> {
    core: &'a AsyncCx,
    ticket: &'a mut LoadTicket,
    shown: Option<(Rc<Cell<ViewId>>, Opening)>,
    reading: Option<LocalBoxFuture<'static, Result<Loaded, CmdError>>>,
}

async fn load_new(
    core: &AsyncCx,
    ticket: &mut LoadTicket,
    shown: Option<(Rc<Cell<ViewId>>, Opening)>,
    load: Load,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    let buffer = ticket.buffer;
    let mut visit = NewVisit {
        core,
        ticket,
        shown,
        reading: None,
    };
    let task = core.clone();
    let reading = visit
        .reading
        .insert(Box::pin(async move { shared(&task, buffer, load).await }));
    match future::select(std::pin::pin!(cancel.cancelled()), reading).await {
        Either::Left(_) => return Err(CmdError::Cancelled),
        Either::Right((result, _)) => result?,
    };
    visit.reading = None;
    Ok(())
}

impl Drop for NewVisit<'_> {
    fn drop(&mut self) {
        let Some(reading) = self.reading.take() else {
            return;
        };
        let buffer = self.ticket.buffer;
        self.ticket.state = None;
        let shown = self.shown.take();
        let discard = move |cx: &mut Cx<'_>| {
            let ed = cx.editor();
            if let Some((view, origin)) = &shown {
                leave_window(ed, buffer, view.get(), origin.previous, origin);
            }
            let joined = ed
                .buffers
                .get(buffer)
                .and_then(|b| b.ext.get::<Loading>())
                .is_some_and(|loading| loading.signal.receiver_count() > 0);
            if !joined {
                ed.kill_buffer(buffer);
            }
            joined
        };
        let joined = self.core.update(&discard);
        if matches!(joined, Ok(false)) {
            return;
        }
        // A future can be dropped inside an update. In that case return the window on the next poll.
        let core = self.core.clone();
        self.core.spawn(TaskScope::Detached, "file visit", async move {
            if joined.is_err() && !core.update(discard).unwrap_or(false) {
                return;
            }
            if reading.await.is_err() {
                let _ = core.update(|cx| cx.editor().kill_buffer(buffer));
            }
        });
    }
}

/// Check for a listing before creating a file buffer or window.
pub async fn dir_listing(
    core: &AsyncCx,
    path: &Path,
    cancel: &CancelToken,
) -> Result<Option<BufferId>, CmdError> {
    listing(core, path, None, cancel, false).await
}

async fn listing(
    core: &AsyncCx,
    path: &Path,
    view: Option<ViewId>,
    cancel: &CancelToken,
    must_exist: bool,
) -> Result<Option<BufferId>, CmdError> {
    match found(core, path, cancel).await? {
        Found::Missing if must_exist && core.read(|r| r.editor().buffers.visiting(path).is_none())? => {
            Err(missing_file(path))
        }
        Found::Dir(dir) => list_dir(core, dir, view, cancel).await.map(Some),
        Found::Listed(file) => match cancellable(cancel, list_file(core, file, view)).await? {
            Err(CmdError::Failed {
                kind: ErrorKind::Unsupported,
                ..
            }) => Ok(None),
            listed => listed.map(Some),
        },
        Found::File | Found::Missing => Ok(None),
    }
}

pub async fn is_directory(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<bool, CmdError> {
    Ok(directory(core, path, cancel).await?.is_some())
}

async fn directory(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<Option<PathBuf>, CmdError> {
    Ok(match found(core, path, cancel).await? {
        Found::Dir(dir) => Some(dir),
        Found::Listed(_) | Found::File | Found::Missing => None,
    })
}

enum Found {
    Dir(PathBuf),
    Listed(PathBuf),
    Missing,
    /// A file or a path whose kind cannot be told.
    File,
}

/// Check before buffer lookup because a previously visited file may now be a directory.
async fn found(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<Found, CmdError> {
    cancel.check()?;
    // Lexical normalization precedes the directory check, so `d/link/..` is `d`.
    let dir = normalize(path);
    let stat = cancellable(cancel, core.services().vfs.stat(&dir)).await?;
    // The stat and a quit can both be ready when the core resumes the visit.
    cancel.check()?;
    Ok(match stat {
        Ok(stat) if stat.kind == FileKind::Dir => Found::Dir(dir),
        Ok(stat) if stat.kind == FileKind::File && lists(core, &dir, stat.len)? => Found::Listed(dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Found::Missing,
        _ => Found::File,
    })
}

fn lists(core: &AsyncCx, path: &Path, len: u64) -> Result<bool, CmdError> {
    core.read(|r| {
        r.editor()
            .reg
            .hooks
            .dir_visitor
            .as_ref()
            .is_some_and(|visitor| visitor.lists(path, len))
    })
    .map_err(CmdError::from)
}

async fn list_dir(
    core: &AsyncCx,
    dir: PathBuf,
    view: Option<ViewId>,
    cancel: &CancelToken,
) -> Result<BufferId, CmdError> {
    let visitor = core.read(|r| r.editor().reg.hooks.dir_visitor.clone())?;
    let Some(visitor) = visitor else {
        let message = format!("{} is a directory", shown(&dir));
        return Err(CmdError::failed(ErrorKind::Unsupported, &message));
    };
    visitor.visit(core.clone(), dir, view, cancel.clone()).await
}

async fn list_file(core: &AsyncCx, file: PathBuf, view: Option<ViewId>) -> Result<BufferId, CmdError> {
    let visitor = core.read(|r| r.editor().reg.hooks.dir_visitor.clone())?;
    let Some(visitor) = visitor else {
        let message = format!("{} is listed by no reader", shown(&file));
        return Err(CmdError::failed(ErrorKind::Unsupported, &message));
    };
    visitor.visit_file(core.clone(), file, view).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Loaded {
    File,
    NewFile,
    Raw,
    /// The original buffer is gone and its windows show this one.
    Merged(BufferId),
}

fn missing_file(path: &Path) -> CmdError {
    CmdError::user(format!("{} does not exist", shown(path)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    /// Merge duplicate visits, but refuse a missing file even if it vanished during the visit.
    Existing,
    Merge,
    /// The edit session checks the surviving draft itself. Git messages need only a preview of the diff.
    Edit,
    Keep,
}

/// Derived structures store positions in 32 bits.
pub const MAX_TEXT_BYTES: u64 = 1 << 32;

/// Must cover mode detection (50,000 bytes) and line ending detection (64 KiB).
pub const FIRST_PART: u64 = 256 * 1024;

pub const PART: u64 = 8 * 1024 * 1024;

pub(super) fn too_large(path: &Path) -> CmdError {
    CmdError::failed(
        ErrorKind::TooLarge,
        &format!("{} is 4 GiB or more; ned opens smaller files", shown(path)),
    )
}

/// Keeps the caller's buffer even if another buffer visits the same file.
pub async fn load(core: &AsyncCx, buffer: BufferId, cancel: &CancelToken) -> Result<Loaded, CmdError> {
    load_with(core, buffer, cancel, Load::Keep).await
}

/// A duplicate visit kills `buffer` and redirects its windows to the existing buffer.
pub async fn load_merging(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
) -> Result<Loaded, CmdError> {
    load_with(core, buffer, cancel, Load::Merge).await
}

/// Loads a file for the callers holding [`LoadTicket`]s. The last ticket stops the read.
pub async fn load_shared(core: &AsyncCx, buffer: BufferId) -> Result<Loaded, CmdError> {
    shared(core, buffer, Load::Merge).await
}

async fn shared(core: &AsyncCx, buffer: BufferId, load: Load) -> Result<Loaded, CmdError> {
    let (signal, stop) = core
        .read(|r| {
            let loading = r.editor().buffers.get(buffer)?.ext.get::<Loading>()?;
            Some((loading.signal.clone(), loading.stop.0.clone()))
        })?
        .ok_or(CmdError::Cancelled)?;
    let mut reading = std::pin::pin!(load_with(core, buffer, &stop, load));
    tokio::select! {
        biased;
        () = signal.closed() => {
            stop.cancel();
            reading.await
        }
        loaded = &mut reading => loaded,
    }
}

async fn load_with(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
    load: Load,
) -> Result<Loaded, CmdError> {
    let unfinished = Unfinished {
        core: core.services().core.clone(),
        buffer,
        armed: true,
    };
    let loaded = load_file(core, buffer, cancel, load).await;
    core.update(|cx| {
        complete_load(cx.editor(), buffer, loaded.clone().map(|_| ()));
    })?;
    unfinished.disarm();
    loaded
}

/// A dropped load must clear `LOADING` on the next update unless it already finished.
struct Unfinished {
    core: CoreSender,
    buffer: BufferId,
    armed: bool,
}

impl Unfinished {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let buffer = self.buffer;
        self.core.apply("visit: a load dropped midway", move |cx| {
            let loading = cx
                .editor()
                .buffers
                .get(buffer)
                .is_some_and(|b| b.flags.contains(BufferFlags::LOADING));
            if loading {
                ended(cx.editor(), buffer, true);
                if let Some(b) = cx.editor().buffers.get_mut(buffer) {
                    b.ext.remove::<Loading>();
                }
            }
        });
    }
}

async fn load_file(
    core: &AsyncCx,
    buffer: BufferId,
    cancel: &CancelToken,
    load: Load,
) -> Result<Loaded, CmdError> {
    let path = core
        .read(|r| {
            r.editor()
                .buffers
                .get(buffer)
                .and_then(|b| b.file.as_ref())
                .map(|f| f.path.clone())
        })?
        .ok_or_else(|| CmdError::user("The buffer visits no file"))?;
    let sv = core.services().clone();
    // Read metadata first so an intervening write is visible to the next sync check.
    let identity = join3(
        sv.vfs.stat(&path),
        sv.vfs.canonicalize(&path),
        sv.vfs.writable(&path),
    );
    let (stat, real, writable) = match cancellable(cancel, identity).await {
        Ok(found) => found,
        Err(cancelled) => return failed(core, buffer, cancelled),
    };
    let stat = match stat {
        Ok(stat) => Some(stat),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            core.update(|cx| identified(cx.editor(), buffer))?;
            return missing(core, buffer, &path, load, cancel).await;
        }
        // The read reports what is wrong with the file.
        Err(_) => None,
    };
    check_kind(core, buffer, &path, stat.as_ref())?;
    // If the real path is unavailable, a file id can still identify a duplicate.
    let real = real.ok();
    let mut others = Vec::new();
    while let Some(twin) =
        core.update(|cx| identify(cx, buffer, real.clone(), stat.as_ref(), load, &others))?
        && load != Load::Keep
    {
        // If the old name disappeared, treat the match as an external rename.
        let into = twin.buffer;
        let old = core
            .read(|r| bound_path(r.editor(), into).map(Path::to_owned))?
            .ok_or(CmdError::Cancelled)?;
        let there = if old == path {
            None
        } else if twin.by_id.is_none() && real.as_deref() != Some(&old) {
            // Two links matched through a cached real path. Check where the older link leads now.
            let current = cancellable(cancel, sv.vfs.canonicalize(&old)).await?;
            if current.ok() != real {
                others.push(into);
                continue;
            }
            None
        } else {
            Some(cancellable(cancel, sv.vfs.stat(&old)).await?)
        };
        cancel.check()?;
        if let (Some(seen), Some(now), Some(there)) = (&twin.by_id, &stat, &there)
            && !same_file(seen, now, there)
        {
            others.push(into);
            continue;
        }
        let follows = matches!(&there, Some(Err(err)) if err.kind() == io::ErrorKind::NotFound);
        core.update(|cx| {
            if !still_bound(cx.editor(), (into, &old), (buffer, &path))
                || identify(cx, buffer, real, stat.as_ref(), load, &others).map(|twin| twin.buffer)
                    != Some(into)
            {
                return Err(CmdError::Cancelled);
            }
            merge(cx, buffer, &path, into, follows);
            Ok(())
        })??;
        return Ok(Loaded::Merged(into));
    }
    core.update(|cx| identified(cx.editor(), buffer))?;
    if matches!(writable, Ok(false)) {
        core.update(|cx| marks::protect(cx.editor(), buffer))?;
    }
    let len = stat.as_ref().map_or(0, |stat| stat.len);
    let git_text = load == Load::Edit && crate::edit_session::git_text(&path);
    if !git_text && len >= MAX_TEXT_BYTES {
        finish(core, buffer, true)?;
        return Err(too_large(&path));
    }
    core.update(|cx| context::start(cx, buffer, &path))?;
    let stat = if !git_text && len > FIRST_PART {
        if stream(core, buffer, &path, stat, cancel).await? {
            return Ok(Loaded::File);
        }
        // A whole read starts over. Even the link target may have changed since the first part.
        let identity = join(sv.vfs.stat(&path), sv.vfs.canonicalize(&path));
        let (stat, real) = match cancellable(cancel, identity).await {
            Ok((stat, real)) => (stat.ok(), real.ok()),
            Err(cancelled) => return failed(core, buffer, cancelled),
        };
        check_kind(core, buffer, &path, stat.as_ref())?;
        core.update(|cx| {
            let file = cx
                .editor()
                .buffers
                .get_mut(buffer)
                .and_then(|b| b.file.as_mut())
                .filter(|file| file.path == path)
                .ok_or(CmdError::Cancelled)?;
            file.set_canonical(real);
            Ok::<_, CmdError>(())
        })??;
        stat
    } else {
        stat
    };
    // Bounded, so a file that grew past the limit since the `stat` is refused too.
    let read = cancellable(cancel, read_text(&*sv.vfs, &path, git_text)).await;
    let (bytes, prefix) = match read {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(err))
            if err.kind() == io::ErrorKind::NotFound && !core.read(|r| text_in(r.editor(), buffer))? =>
        {
            return missing(core, buffer, &path, load, cancel).await;
        }
        Ok(Err(err)) if err.kind() == io::ErrorKind::FileTooLarge => {
            finish(core, buffer, true)?;
            return Err(too_large(&path));
        }
        Ok(Err(err)) => {
            finish(core, buffer, true)?;
            return Err(unreadable(&path, &err));
        }
        Err(cancelled) => return failed(core, buffer, cancelled),
    };
    let decoding = sv.cpu.run(Prio::Interactive, cancel.clone(), move |_| {
        if git_text {
            let decoded = match decode_git_text(&bytes) {
                Ok((text, meta)) => Decoded::text(text, meta),
                Err(err) => Decoded::TooRaw(err),
            };
            (decoded, xxh3_128(&bytes))
        } else {
            decode_whole(&bytes)
        }
    });
    match decoding.await {
        Ok((decoded, hash)) => fill(core, buffer, &path, decoded, (stat, hash, prefix)),
        Err(cancelled) => {
            finish(core, buffer, true)?;
            Err(cancelled.into())
        }
    }
}

fn check_kind(core: &AsyncCx, buffer: BufferId, path: &Path, stat: Option<&Stat>) -> Result<(), CmdError> {
    if stat.is_some_and(|stat| stat.kind == FileKind::Other) {
        // A FIFO's open would block an I/O worker until a writer comes; a device may never end.
        finish(core, buffer, true)?;
        let message = format!("Cannot read {}: not a regular file", shown(path));
        return Err(CmdError::failed(ErrorKind::InvalidArgument, &message));
    }
    Ok(())
}

/// Stop early only after a complete scissors line. In that case the fingerprint covers a prefix.
pub(super) async fn read_text(
    vfs: &dyn Vfs,
    path: &Path,
    git_text: bool,
) -> io::Result<(Bytes, Option<usize>)> {
    if git_text {
        let mut limit = 3 << 20;
        while limit < MAX_TEXT_BYTES {
            let (bytes, more) = vfs.read_head(path, limit).await?;
            if !more || scissors(&bytes).is_some() {
                let prefix = more.then_some(bytes.len());
                return Ok((bytes, prefix));
            }
            limit *= 2;
        }
    }
    Ok((vfs.read_max(path, MAX_TEXT_BYTES - 1).await?, None))
}

fn scissors(bytes: &[u8]) -> Option<usize> {
    let line = crate::edit_session::SCISSORS.as_bytes();
    memchr::memmem::find_iter(bytes, line).find(|&at| {
        let rest = &bytes[at + line.len()..];
        (at == 0 || bytes[at - 1] == b'\n') && (rest.starts_with(b"\n") || rest.starts_with(b"\r\n"))
    })
}

pub(super) fn decode_git_text(bytes: &[u8]) -> Result<(Text, TextMeta), DecodeError> {
    let message = scissors(bytes).unwrap_or(bytes.len());
    // A diff may contain text in any encoding, or end inside a character at the preview limit.
    if std::str::from_utf8(&bytes[..message]).is_ok() {
        decode(String::from_utf8_lossy(bytes).as_bytes())
    } else {
        // Keep every byte of a non-UTF-8 message or todo line in a reversible single-byte encoding.
        super::encoding::decode_in(bytes, encoding_rs::WINDOWS_1252)
    }
}

pub(super) fn bound_path(ed: &Editor, id: BufferId) -> Option<&Path> {
    Some(ed.buffers.get(id)?.file.as_ref()?.path.as_path())
}

fn still_bound(ed: &Editor, existing: (BufferId, &Path), opening: (BufferId, &Path)) -> bool {
    [existing, opening]
        .into_iter()
        .all(|(id, path)| bound_path(ed, id) == Some(path))
}

struct Twin {
    buffer: BufferId,
    /// Last known metadata when the match relies on file ID alone.
    by_id: Option<Stat>,
}

/// Deleted file IDs can be reused. Check the old name or, failing that, the size and time
/// a rename would have preserved.
fn same_file(seen: &Stat, now: &Stat, there: &io::Result<Stat>) -> bool {
    match there {
        Ok(there) => there.id == now.id,
        Err(_) => (seen.len, seen.mtime) == (now.len, now.mtime),
    }
}

fn identify(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    real: Option<PathBuf>,
    stat: Option<&Stat>,
    load: Load,
    others: &[BufferId],
) -> Option<Twin> {
    let ed = cx.editor();
    let id = stat.and_then(|stat| stat.id);
    let twin = ed.buffers.iter().find_map(|(other, b)| {
        let file = b
            .file
            .as_ref()
            .filter(|_| other != buffer && !others.contains(&other))?;
        let same_path = real
            .as_deref()
            .is_some_and(|real| file.canonical.as_deref() == Some(real) || file.path == real);
        if same_path {
            return Some(Twin {
                buffer: other,
                by_id: None,
            });
        }
        // Hard links share a file ID even when their canonical paths differ.
        let seen = seen_stat(b)?;
        (id.is_some() && seen.id == id).then(|| Twin {
            buffer: other,
            by_id: Some(seen.clone()),
        })
    });
    if (twin.is_none() || load == Load::Keep)
        && let Some(file) = ed.buffers.get_mut(buffer).and_then(|b| b.file.as_mut())
    {
        file.set_canonical(real);
    }
    twin
}

fn seen_stat(b: &Buffer) -> Option<&Stat> {
    match b.ext.get::<FileSync>() {
        Some(sync) => sync.stat.as_ref(),
        None => b.file.as_ref()?.stat.as_ref(),
    }
}

pub(super) fn seen_id(b: &Buffer) -> Option<FileId> {
    seen_stat(b)?.id
}

/// A deleted file's ID can be reused before the watcher reports the deletion.
pub async fn showing(
    core: &AsyncCx,
    path: &Path,
    stat: Option<&Stat>,
    cancel: &CancelToken,
) -> Result<Option<BufferId>, CmdError> {
    let mut stale = Vec::new();
    loop {
        if let Some(buffer) = core.read(|r| r.editor().buffers.visiting(path))? {
            return Ok(Some(buffer));
        }
        let Some(id) = stat.and_then(|s| s.id) else {
            return Ok(None);
        };
        let candidate = core.read(|r| {
            r.editor().buffers.iter().find_map(|(buffer, b)| {
                let file = b.file.as_ref()?;
                (seen_id(b) == Some(id) && !stale.contains(&buffer)).then(|| (buffer, file.path.clone()))
            })
        })?;
        let Some((buffer, other)) = candidate else {
            return Ok(None);
        };
        let now = super::save::destination_stat(core, &other, cancel).await?;
        check_binding(core, buffer, &other, &other, cancel).await?;
        if now.is_some_and(|s| s.id == Some(id)) {
            return Ok(Some(buffer));
        }
        stale.push(buffer);
    }
}

pub(super) fn redirect(ed: &mut Editor, buffer: BufferId, into: BufferId) {
    let views: Vec<ViewId> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buffer)
        .map(|(id, _)| id)
        .collect();
    crate::server::visit_resolved(ed, &views, buffer, into);
    for view in views {
        ed.show_buffer(view, into);
    }
    crate::session::restore::file_loaded(ed, buffer, into);
    let target = LoadTicket::of(ed, into);
    if let Some(loading) = ed
        .buffers
        .get_mut(buffer)
        .and_then(|b| b.ext.get_mut::<Loading>())
    {
        loading.signal.send_replace(LoadState::Merged(target));
        let windows = mem::take(&mut loading.windows);
        if let Some(next) = ed.buffers.get_mut(into).and_then(|b| b.ext.get_mut::<Loading>()) {
            next.windows.extend(windows);
        }
    }
    ed.kill_buffer(buffer);
}

fn merge(cx: &mut Cx<'_>, buffer: BufferId, path: &Path, into: BufferId, follows: bool) {
    let ed = cx.editor();
    redirect(ed, buffer, into);
    if follows {
        renamed(cx, into, path.to_path_buf());
    } else if let Some(other) = ed
        .buffers
        .get(into)
        .and_then(|b| b.file.as_ref())
        .map(|f| shown(&f.path))
    {
        ed.message_literal(format!("{} and {other} are the same file", shown(path)));
    }
}

enum Decoded {
    Text(Text, FileForm),
    Raw(Text, DecodeError),
    TooRaw(DecodeError),
}

impl Decoded {
    fn text(text: Text, meta: TextMeta) -> Self {
        let form = FileForm::read(&text, meta);
        Self::Text(text, form)
    }
}

fn decode_whole(bytes: &[u8]) -> (Decoded, u128) {
    let hash = xxh3_128(bytes);
    let decoded = match decode(bytes) {
        Ok((text, meta)) => Decoded::text(text, meta),
        Err(DecodeError::TooLarge) => Decoded::TooRaw(DecodeError::TooLarge),
        Err(err) if !raw_fits(bytes.len()) => Decoded::TooRaw(err),
        Err(err) => Decoded::Raw(raw_view(bytes), err),
    };
    (decoded, hash)
}

/// Local elevation cannot grant access on a remote host.
fn unreadable(path: &Path, err: &io::Error) -> CmdError {
    let message = format!("Cannot read {}: {}", shown(path), io_reason(err));
    if ned_platform::fs::privileged::is_refusal(err) && !ned_platform::fs::ssh::is_remote(path) {
        CmdError::ReadDenied {
            path: Arc::from(path),
            message: message.into(),
        }
    } else {
        CmdError::failed(ErrorKind::of_io(err), &message)
    }
}

/// A raw view can require four bytes per input byte for octal escapes.
pub(super) fn raw_fits(len: usize) -> bool {
    u64::try_from(len).unwrap_or(u64::MAX) <= (MAX_TEXT_BYTES - 1) / 4
}

fn fill(
    core: &AsyncCx,
    buffer: BufferId,
    path: &Path,
    decoded: Decoded,
    (stat, hash, prefix): (Option<Stat>, u128, Option<usize>),
) -> Result<Loaded, CmdError> {
    let (text, form, raw) = match decoded {
        Decoded::Text(text, form) => (text, form, None),
        Decoded::Raw(text, err) => (text, FileForm::default(), Some(err)),
        Decoded::TooRaw(DecodeError::TooLarge) => {
            finish(core, buffer, true)?;
            return Err(too_large(path));
        }
        Decoded::TooRaw(err) => {
            finish(core, buffer, true)?;
            let message = format!("{} is {err} and too large to show raw", shown(path));
            return Err(CmdError::failed(err.kind(), &message));
        }
    };
    core.update(|cx| {
        let streamed = cx
            .editor()
            .buffers
            .get_mut(buffer)
            .and_then(|b| b.ext.remove::<Streamed>())
            .is_some();
        // A raw view drops the mode chosen by the streamed first part.
        if streamed
            && raw.is_some()
            && let Err(err) = activate::set_major(cx, buffer, PLAIN)
        {
            cx.editor().report_error("set_mode", &CmdError::from(err));
        }
        let ed = cx.editor();
        if streamed {
            replace_parts(ed, buffer, &text);
        }
        let Some(b) = ed.buffers.get_mut(buffer) else {
            ned_base::defer_drop(text);
            return Err(CmdError::Cancelled);
        };
        b.load(text.clone(), form);
        b.flags.remove(BufferFlags::LOADING);
        if raw.is_some() {
            b.flags.insert(BufferFlags::READ_ONLY);
        }
        if let Some(file) = b.file.as_mut() {
            file.stat.clone_from(&stat);
        }
        let synced = Synced {
            text,
            form,
            stat,
            hash: Some(hash),
        };
        sync::loaded(cx, buffer, synced, raw.is_some());
        if let Some(sync) = sync::sync_mut(cx.editor(), buffer) {
            sync.hash_prefix = prefix;
        }
        match &raw {
            // Image and PDF viewers read the file themselves even if text decoding failed.
            Some(_) if crate::image::Format::of_path(path).is_some() || is_pdf(path) => {
                activate::visited(cx, buffer)
            }
            Some(err) => {
                let ed = cx.editor();
                let hint = crate::keymap::describe::substitute_keys(
                    ed,
                    buffer,
                    r"\[file.set_encoding] reopens it in its encoding, \[hex.mode] shows its bytes",
                );
                ed.message_literal(format!(
                    "{} is {err}: it shows raw and read-only; {hint}",
                    shown(path)
                ));
            }
            None => activate::visited(cx, buffer),
        }
        visited(cx, buffer, path);
        Ok(())
    })??;
    Ok(if raw.is_some() { Loaded::Raw } else { Loaded::File })
}

/// Restart a clean hex view with the first rows of a new read. The old rows can take
/// several GiB, so drop them off the core without copying them into an undo record.
pub fn reload_hex(ed: &mut Editor, buffer: BufferId, text: Text) -> Result<(), CmdError> {
    ed.flush(buffer);
    let b = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?;
    if !b.is_hex() || b.modified() || b.open_tx().is_some() || ed.ending() {
        return Err(CmdError::Cancelled);
    }
    let old = b.text().clone();
    replace_parts(ed, buffer, &text);
    let b = ed.buffers.get_mut(buffer).ok_or(CmdError::Cancelled)?;
    b.load(text, b.form());
    ned_base::defer_drop(old);
    Ok(())
}

/// A full reread may replace the streamed prefix with another file. Reset derived positions
/// but keep window cursors within the new text.
fn replace_parts(ed: &mut Editor, buffer: BufferId, text: &Text) {
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let mut change = ChangeSet::builder(b.text().len());
    change.delete(0..b.text().len());
    b.map_derived(&change.build());
    for (_, view) in ed.views.iter_mut().filter(|(_, v)| v.buffer == buffer) {
        view.sels
            .map_with(Assoc::Before, |p, _| text.floor_char_boundary(p.min(text.len())));
    }
}

fn is_pdf(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

/// The first stable part has activated the mode while the rest is still loading.
struct Streamed;

/// File settings can take effect as soon as the mode is active, even during a streamed load.
pub(crate) fn text_in(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers
        .get(buffer)
        .is_some_and(|b| !b.flags.contains(BufferFlags::LOADING) || b.ext.get::<Streamed>().is_some())
}

struct Stream {
    form: FileForm,
    after_cr: bool,
    awaiting_break: bool,
    /// CRs are breaks only if no LF follows. Keep the prefix until the first LF or EOF.
    cr_prefix: Option<String>,
    hasher: Xxh3Default,
    /// The start of a character the last part cut, which the next part completes.
    carry: Vec<u8>,
    /// File offset includes the BOM and any incomplete character in `carry`.
    read: u64,
    len: usize,
}

enum Part {
    Pending,
    First(Text),
    More(Text, Arc<ChangeSet>),
}

impl Stream {
    /// UTF-16 and invalid UTF-8 require a whole read.
    fn start(first: &[u8]) -> Option<(Stream, Part)> {
        if !is_utf8_or_unmarked(first) {
            return None;
        }
        let head = utf8_prefix(first, false)?;
        let (text, meta) = decode(head.as_bytes()).ok()?;
        let whole = head.len();
        let mut hasher = Xxh3Default::new();
        hasher.update(first);
        let form = FileForm::read(&text, meta);
        let cr_prefix = form.cr_only().then(|| head.to_owned());
        let stream = Stream {
            form,
            cr_prefix,
            after_cr: head.ends_with('\r'),
            awaiting_break: !head.contains(['\r', '\n']),
            hasher,
            carry: first[whole..].to_vec(),
            read: u64::try_from(first.len()).unwrap_or(u64::MAX),
            len: text.len(),
        };
        let part = if stream.cr_prefix.is_some() {
            Part::Pending
        } else {
            Part::First(text)
        };
        Some((stream, part))
    }

    fn next(&mut self, bytes: &[u8], last: bool) -> Option<Part> {
        self.hasher.update(bytes);
        self.read += u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let joined: Cow<'_, [u8]> = if self.carry.is_empty() {
            Cow::Borrowed(bytes)
        } else {
            let mut joined = mem::take(&mut self.carry);
            joined.extend_from_slice(bytes);
            Cow::Owned(joined)
        };
        let decoded = utf8_prefix(&joined, last)?;
        self.carry = joined[decoded.len()..].to_vec();
        if self.awaiting_break && decoded.contains('\r') && !decoded.contains('\n') {
            self.cr_prefix.get_or_insert_with(String::new);
        }
        let pending;
        let decoded = if let Some(prefix) = &mut self.cr_prefix {
            prefix.push_str(decoded);
            if !last && !decoded.contains('\n') {
                return Some(Part::Pending);
            }
            pending = self.cr_prefix.take()?;
            if !self.awaiting_break {
                let (text, meta) = decode(pending.as_bytes()).ok()?;
                self.form = FileForm::read(&text, meta);
                self.after_cr = pending.ends_with('\r');
                self.len = text.len();
                return Some(Part::First(text));
            }
            pending.as_str()
        } else {
            decoded
        };
        let normalized;
        let mut decoded = decoded;
        let first_break = self.awaiting_break && decoded.contains(['\r', '\n']);
        if first_break {
            self.awaiting_break = false;
            self.form.meta.eol = super::encoding::line_ending_of(decoded);
            if !decoded.contains('\n') {
                normalized = decoded.replace('\r', "\n");
                decoded = &normalized;
            }
        }
        let text = Text::from(decoded);
        let mut changes = ChangeSet::builder(self.len);
        changes.insert(self.len, decoded);
        if first_break {
            self.form = FileForm::read(&text, self.form.meta);
        } else {
            self.form.append(decoded, self.after_cr);
        }
        if !decoded.is_empty() {
            self.after_cr = decoded.ends_with('\r');
        }
        self.len += decoded.len();
        Some(Part::More(text, Arc::new(changes.build())))
    }
}

/// Returns `false` to start over with a whole read when parts are unavailable, the bytes do not
/// decode as UTF-8 or the file changed while it was read.
async fn stream(
    core: &AsyncCx,
    buffer: BufferId,
    path: &Path,
    stat: Option<Stat>,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    let sv = core.services().clone();
    let first = match cancellable(cancel, sv.vfs.read_at(path, 0, FIRST_PART)).await {
        Ok(Ok(first)) => first,
        // No parts here, or a file gone meanwhile: the whole read says what is wrong.
        Ok(Err(_)) => return Ok(false),
        Err(cancelled) => return failed(core, buffer, cancelled),
    };
    let started = sv
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| Stream::start(&first));
    let (stream, part) = match started.await {
        Ok(Some(started)) => started,
        Ok(None) => return Ok(false),
        Err(cancelled) => return failed(core, buffer, cancelled.into()),
    };
    if let Err(err) = core.update(|cx| show_part(cx, buffer, part, stream.form))? {
        return failed(core, buffer, err);
    }
    rest(core, buffer, path, stat, stream, cancel).await
}

async fn rest(
    core: &AsyncCx,
    buffer: BufferId,
    path: &Path,
    stat: Option<Stat>,
    mut stream: Stream,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    let sv = core.services().clone();
    loop {
        let bytes = match cancellable(cancel, sv.vfs.read_at(path, stream.read, PART)).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(err)) => {
                let message = format!("Cannot read {}: {}", shown(path), io_reason(&err));
                return failed(core, buffer, CmdError::failed(ErrorKind::of_io(&err), &message));
            }
            Err(cancelled) => return failed(core, buffer, cancelled),
        };
        if stream.read.saturating_add(bytes.len() as u64) >= MAX_TEXT_BYTES {
            return failed(core, buffer, too_large(path));
        }
        let last = (bytes.len() as u64) < PART;
        let decoding = sv.cpu.run(Prio::Interactive, cancel.clone(), move |_| {
            let part = stream.next(&bytes, last);
            (stream, part)
        });
        let part = match decoding.await {
            Ok((carried, part)) => {
                stream = carried;
                part
            }
            Err(cancelled) => return failed(core, buffer, cancelled.into()),
        };
        let Some(part) = part else {
            return Ok(false);
        };
        if last {
            let now = match cancellable(cancel, sv.vfs.stat(path)).await {
                Ok(now) => now.ok(),
                Err(cancelled) => return failed(core, buffer, cancelled),
            };
            if now != stat || now.as_ref().is_none_or(|s| s.len != stream.read) {
                match grew(core, path, stat.as_ref(), now.as_ref(), &stream, cancel).await {
                    Ok(true) => {}
                    Ok(false) => return Ok(false),
                    Err(err) => return failed(core, buffer, err),
                }
            }
            let more = now.as_ref().is_some_and(|s| s.len > stream.read);
            let hash = stream.hasher.digest128();
            core.update(|cx| {
                show_part(cx, buffer, part, stream.form)?;
                finish_stream(cx, buffer, path, if more { stat } else { now }, hash)?;
                if more {
                    sync::requeue(cx, buffer);
                }
                Ok::<_, CmdError>(())
            })??;
            return Ok(true);
        }
        if let Err(err) = core.update(|cx| show_part(cx, buffer, part, stream.form))? {
            return failed(core, buffer, err);
        }
    }
}

/// A writer can replace the start of a file without changing its id. A busy log can keep growing
/// while we check it, so compare just the bytes already read.
async fn grew(
    core: &AsyncCx,
    path: &Path,
    first: Option<&Stat>,
    now: Option<&Stat>,
    stream: &Stream,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    let Some((first, now)) = first.zip(now) else {
        return Ok(false);
    };
    if now.kind != FileKind::File
        || first.id.is_none()
        || first.id != now.id
        || stream.read < first.len
        || now.len < stream.read
    {
        return Ok(false);
    }
    let sv = core.services();
    let mut prefix = Xxh3Default::new();
    let mut offset = 0;
    while offset < stream.read {
        let len = PART.min(stream.read - offset);
        let Ok(bytes) = cancellable(cancel, sv.vfs.read_at(path, offset, len)).await? else {
            return Ok(false);
        };
        if bytes.len() as u64 != len {
            return Ok(false);
        }
        prefix = sv
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |_| {
                prefix.update(&bytes);
                prefix
            })
            .await?;
        offset += len;
    }
    Ok(prefix.digest128() == stream.hasher.digest128())
}

fn first_part(cx: &mut Cx<'_>, buffer: BufferId, text: Text, form: FileForm) -> Result<(), CmdError> {
    let Some(b) = cx.editor().buffers.get_mut(buffer) else {
        ned_base::defer_drop(text);
        return Err(CmdError::Cancelled);
    };
    b.load(text, form);
    b.ext.insert(Streamed);
    activate::visited(cx, buffer);
    Ok(())
}

fn show_part(cx: &mut Cx<'_>, buffer: BufferId, part: Part, form: FileForm) -> Result<(), CmdError> {
    let (text, changes) = match part {
        Part::Pending => return Ok(()),
        Part::First(text) => return first_part(cx, buffer, text, form),
        Part::More(text, _) if text.is_empty() => return Ok(()),
        Part::More(text, changes) => (text, changes),
    };
    let ed = cx.editor();
    let b = ed
        .buffers
        .get_mut(buffer)
        .filter(|b| b.ext.get::<Streamed>().is_some() && b.text().len() == changes.len_before())
        .ok_or(CmdError::Cancelled)?;
    b.form = form;
    let version = b.append_loaded(&text, Arc::clone(&changes));
    b.map_derived(&changes);
    let change: Payload = Arc::new(BufferChange {
        buffer,
        version,
        changes,
        origin: Origin::Disk,
        history_navigation: false,
    });
    ed.queue_event(
        EventKind::BufferChanged,
        Some(buffer),
        vec![Value::Handle(Handle::Payload(change))],
    );
    // Sync now because the change log may not span two parts.
    crate::syntax::sched::sync(ed, buffer);
    Ok(())
}

fn finish_stream(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    path: &Path,
    stat: Option<Stat>,
    hash: u128,
) -> Result<(), CmdError> {
    let ed = cx.editor();
    let b = ed.buffers.get_mut(buffer).ok_or(CmdError::Cancelled)?;
    b.ext.remove::<Streamed>();
    b.flags.remove(BufferFlags::LOADING);
    if let Some(file) = b.file.as_mut() {
        file.stat.clone_from(&stat);
    }
    let synced = Synced {
        text: b.text().clone(),
        form: b.form(),
        stat,
        hash: Some(hash),
    };
    crate::syntax::sched::mark(ed, buffer);
    sync::loaded(cx, buffer, synced, false);
    visited(cx, buffer, path);
    Ok(())
}

fn failed<T>(core: &AsyncCx, buffer: BufferId, err: CmdError) -> Result<T, CmdError> {
    finish(core, buffer, true)?;
    Err(err)
}

/// A file may disappear between completion, stat and read. Only visits that allow a new
/// file create its parent directories and start an empty buffer.
async fn missing(
    core: &AsyncCx,
    buffer: BufferId,
    path: &Path,
    load: Load,
    cancel: &CancelToken,
) -> Result<Loaded, CmdError> {
    if load == Load::Existing {
        return failed(core, buffer, missing_file(path));
    }
    if super::local_gpg(path) {
        return failed(
            core,
            buffer,
            CmdError::user("ned cannot create encrypted .gpg files"),
        );
    }
    if let Some(dir) = path.parent()
        && let Err(err) = cancellable(cancel, core.services().vfs.create_dir_all(dir)).await?
    {
        let line = format!("Cannot create {}: {}", shown(dir), io_reason(&err));
        core.update(|cx| cx.editor().messages.push(line))?;
    }
    let protected = match path.parent() {
        Some(dir) => matches!(
            cancellable(cancel, core.services().vfs.writable(dir)).await?,
            Ok(false)
        ),
        None => false,
    };
    cancel.check()?;
    finish(core, buffer, false)?;
    core.update(|cx| {
        if cx.editor().buffers.get(buffer).is_none() {
            return Err(CmdError::Cancelled);
        }
        context::start(cx, buffer, path);
        if protected {
            marks::protect(cx.editor(), buffer);
            cx.editor()
                .message("File not found and directory write-protected");
        } else {
            cx.editor().message("(New file)");
        }
        let synced = Synced {
            text: Text::default(),
            form: FileForm::default(),
            stat: None,
            hash: None,
        };
        sync::loaded(cx, buffer, synced, false);
        activate::visited(cx, buffer);
        context::new_file_meta_of(cx.editor(), buffer);
        visited(cx, buffer, path);
        Ok(())
    })??;
    Ok(Loaded::NewFile)
}

pub(super) fn visited(cx: &mut Cx<'_>, buffer: BufferId, path: &Path) {
    let data = BTreeMap::from([
        (Arc::from("buffer"), Value::Handle(Handle::Buffer(buffer))),
        (
            Arc::from("path"),
            Value::Str(Arc::from(ned_platform::path::shown(path).as_ref())),
        ),
    ]);
    cx.editor().queue_event(
        EventKind::Feature(Arc::from(VISITED)),
        Some(buffer),
        vec![Value::Map(Rc::new(data))],
    );
    remember(cx, buffer, path);
    super::left_copies::tell(cx, buffer);
}

/// Selecting another window also counts as a visit for the recent files list.
pub(crate) fn revisited(cx: &mut Cx<'_>, buffer: BufferId, path: &Path) {
    let recent = cx.services().store.journal::<RecentFiles>();
    if !recent.read(|files| files.iter().next().is_some_and(|file| file.path == path)) {
        remember(cx, buffer, path);
    }
}

fn remember(cx: &mut Cx<'_>, buffer: BufferId, path: &Path) {
    if !excluded(cx.editor(), buffer, &path.to_string_lossy()) {
        let record = RecentRecord::visit(path, SystemTime::now());
        cx.services().store.journal::<RecentFiles>().append(record);
    }
}

#[derive(Debug, Default)]
struct Exclusions {
    patterns: Vec<Arc<str>>,
    set: Option<regex::RegexSet>,
}

fn exclusions(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let patterns = opt(ed, RECENT_EXCLUDE, BufferId::default(), ViewId::default());
    let set =
        regex::RegexSet::new(patterns.iter().map(|s| &**s)).map_err(|e| CmdError::user(e.to_string()))?;
    ed.ext.insert(Exclusions {
        patterns,
        set: Some(set),
    });
    Ok(Value::Nil)
}

fn excluded(ed: &mut Editor, buffer: BufferId, path: &str) -> bool {
    let patterns = opt(ed, RECENT_EXCLUDE, buffer, ViewId::default());
    let cache = ed.ext.get_or_default::<Exclusions>();
    if cache.patterns != patterns {
        cache.set = regex::RegexSet::new(patterns.iter().map(|p| &**p)).ok();
        cache.patterns = patterns;
    }
    cache.set.as_ref().is_some_and(|set| set.is_match(path))
}

/// Keep failed loads read-only so the user cannot save a partial read over the file.
fn finish(core: &AsyncCx, buffer: BufferId, failed: bool) -> Result<(), CmdError> {
    core.update(|cx| ended(cx.editor(), buffer, failed))?;
    Ok(())
}

fn ended(ed: &mut Editor, buffer: BufferId, failed: bool) {
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.ext.remove::<Streamed>();
        b.flags.remove(BufferFlags::LOADING);
        if failed {
            b.flags.insert(BufferFlags::READ_ONLY);
        }
    }
    if failed {
        context::stop(ed, buffer);
    }
}

#[derive(Clone)]
enum LoadState {
    Finding,
    Reading,
    Merged(LoadTicket),
    Ended(Result<(), CmdError>),
}

pub(super) fn complete_load(ed: &mut Editor, buffer: BufferId, result: Result<(), CmdError>) {
    if result.is_ok() {
        crate::session::restore::file_loaded(ed, buffer, buffer);
    }
    if let Some(loading) = ed.buffers.get_mut(buffer).and_then(|b| b.ext.remove::<Loading>()) {
        loading.signal.send_replace(LoadState::Ended(result));
    }
}

fn identified(ed: &Editor, buffer: BufferId) {
    if let Some(loading) = ed.buffers.get(buffer).and_then(|b| b.ext.get::<Loading>()) {
        loading.signal.send_replace(LoadState::Reading);
    }
}

/// Killing the buffer stops the load even if a caller still holds a ticket.
struct Loading {
    signal: watch::Sender<LoadState>,
    stop: CancelOnDrop,
    /// Each shown caller follows its own window until the shared read ends.
    windows: SmallVec<[Rc<Cell<ViewId>>; 1]>,
}

impl Loading {
    fn track(&mut self, view: ViewId) -> Rc<Cell<ViewId>> {
        let window = Rc::new(Cell::new(view));
        self.windows.push(Rc::clone(&window));
        window
    }
}

/// A visit's identity and outcome, retained by callers that join it, even if its buffer merges.
#[derive(Clone)]
pub struct LoadTicket {
    buffer: BufferId,
    state: Option<watch::Receiver<LoadState>>,
}

impl LoadTicket {
    /// Joins the visit in the same editor turn that found its buffer.
    pub fn of(ed: &Editor, buffer: BufferId) -> Self {
        let state = ed
            .buffers
            .get(buffer)
            .and_then(|b| b.ext.get::<Loading>())
            .map(|loading| loading.signal.subscribe());
        Self { buffer, state }
    }

    /// Check reused buffers even when the visit started a new load that later merged.
    pub async fn ready(
        self,
        core: &AsyncCx,
        path: &Path,
        created: bool,
        cancel: &CancelToken,
    ) -> Result<BufferId, CmdError> {
        let original = self.buffer;
        let id = self.wait(true, cancel).await?;
        cancel.check()?;
        if !created || id != original {
            let bound = core
                .read(|r| bound_path(r.editor(), id).map(Path::to_owned))?
                .ok_or(CmdError::Cancelled)?;
            cancellable(cancel, sync::check(core, id)).await??;
            check_binding(core, id, &bound, path, cancel).await?;
        }
        Ok(id)
    }

    /// Returns the surviving buffer once identified, or once fully loaded when `contents` is true.
    pub async fn wait(mut self, contents: bool, cancel: &CancelToken) -> Result<BufferId, CmdError> {
        while let Some(rx) = self.state.as_mut() {
            let state = rx.borrow_and_update().clone();
            match state {
                LoadState::Reading if !contents => break,
                LoadState::Finding | LoadState::Reading => {
                    cancellable(cancel, rx.changed())
                        .await?
                        .map_err(|_| CmdError::Cancelled)?;
                }
                LoadState::Merged(target) => self = target,
                LoadState::Ended(result) => {
                    result?;
                    break;
                }
            }
        }
        Ok(self.buffer)
    }
}

/// Waits for the complete text of this specific buffer (a save must still write its own buffer).
pub async fn wait_loaded(core: &AsyncCx, buffer: BufferId, cancel: &CancelToken) -> Result<(), CmdError> {
    let ticket = core
        .read(|r| {
            r.editor()
                .buffers
                .get(buffer)
                .map(|_| LoadTicket::of(r.editor(), buffer))
        })?
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    if ticket.wait(true, cancel).await? != buffer {
        return Err(CmdError::Cancelled);
    }
    Ok(())
}

/// Expand `~` but leave `~user` literal. Windows WSL shares become `/wsl:` paths.
pub fn resolve_path(dir: &Path, name: &Path) -> PathBuf {
    let name = ned_platform::path::expand_tilde(name);
    let path = if ned_platform::fs::ssh::is_absolute(&name) {
        name
    } else {
        Cow::Owned(ned_platform::path::into_shown(dir.join(name)))
    };
    match ned_platform::fs::ssh::as_remote(&path) {
        Cow::Owned(remote) => remote,
        Cow::Borrowed(_) => path.into_owned(),
    }
}

/// Resolves a name read from a buffer's text. Absolute POSIX paths and `~` belong to the
/// buffer's host. A name typed at a file prompt follows [`resolve_path`] instead.
pub fn resolve_in_text(dir: &Path, name: &Path) -> PathBuf {
    if let Some(host) = ned_platform::fs::ssh::RemoteName::parse(dir) {
        if name.starts_with("~") {
            return host.with_path(name).to_path();
        }
        if ned_platform::path::is_posix_absolute(name) {
            let path = ned_platform::remote::names::remote_name(&host.prefix(), name);
            return resolve_path(dir, &path);
        }
    }
    resolve_path(dir, name)
}

pub fn shown(path: &Path) -> Arc<str> {
    Arc::from(abbreviate(path))
}

pub fn abbreviate(path: &Path) -> String {
    abbreviated(path, ned_platform::dirs::home().as_deref(), Style::HOST)
}

pub fn abbreviate_dir(dir: &Path) -> String {
    Style::HOST.with_trailing_separator(abbreviate(dir))
}

fn abbreviated(path: &Path, home: Option<&Path>, style: Style) -> String {
    let home = home.map(Path::to_string_lossy);
    ned_platform::path::abbreviated_in(&path.to_string_lossy(), home.as_deref(), style)
}

/// Queue [`RENAMED`] last so listeners see the updated binding and watch.
pub fn renamed(cx: &mut Cx<'_>, buf: BufferId, path: PathBuf) {
    let visit = recent_visit(cx, buf);
    rename_visit(cx, buf, path, visit);
}

fn recent_visit(cx: &mut Cx<'_>, buf: BufferId) -> Option<u64> {
    let recent = cx.services().store.journal::<RecentFiles>();
    let file = cx.editor().buffers.get(buf)?.file.as_ref()?;
    recent.read(|files| files.visit_number(&file.path))
}

fn rename_visit(cx: &mut Cx<'_>, buf: BufferId, path: PathBuf, visit: Option<u64>) {
    let ed = cx.editor();
    ed.flush(buf);
    let redetect = ed
        .buffers
        .get(buf)
        .and_then(|b| b.file.as_ref())
        .is_some_and(|file| file.path.file_name() != path.file_name())
        && !sync::state(ed, buf).is_some_and(FileSync::is_raw)
        && {
            let mode = detect::detect_buffer(ed, buf)
                .or_else(|| crate::mode::named(ed, detect::TEXT_MODE))
                .unwrap_or(PLAIN);
            ed.buffers.get(buf).is_some_and(|b| b.major == mode)
        };
    let Some(b) = ed.buffers.get_mut(buf) else {
        return;
    };
    let Some(file) = b.file.as_mut() else {
        return;
    };
    let old = mem::replace(&mut file.path, path.clone());
    file.canonical = None;
    b.dir = visit_dir(&path);
    if b.ext.get::<NameBase>().is_some() {
        name_after_path(ed, buf, &path);
    }
    crate::view::history::file_renamed(ed, buf);
    if let Some(visit) = visit {
        // Another instance may already have visited a new file at the old path.
        if ed.buffers.visiting(&old).is_none() {
            cx.services()
                .store
                .journal::<RecentFiles>()
                .forget_if_current(&old, visit);
        }
        remember(cx, buf, &path);
    }
    sync::renamed(cx, buf, &path);
    context::start(cx, buf, &path);
    if redetect {
        activate::saved_as(cx, buf, &path);
    }
    crate::image::file_moved(cx.editor(), buf, &old, &path);
    let shown = |p: &Path| Value::Str(Arc::from(ned_platform::path::shown(p).as_ref()));
    let data = BTreeMap::from([
        (Arc::from("buffer"), Value::Handle(Handle::Buffer(buf))),
        (Arc::from("old"), shown(&old)),
        (Arc::from("new"), shown(&path)),
    ]);
    cx.editor().queue_event(
        EventKind::Feature(Arc::from(RENAMED)),
        Some(buf),
        vec![Value::Map(Rc::new(data))],
    );
}

pub(super) fn bind_saved_file(cx: &mut Cx<'_>, buffer: BufferId, path: &Path) {
    let ed = cx.editor();
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    if b.file.as_ref().is_some_and(|f| f.path == path) {
        return;
    }
    // Only a revision written to the new file can mark this binding clean.
    b.forget_saved();
    if b.file.as_ref().is_some_and(|f| f.write_protected)
        && !b.explicitly_read_only()
        && !crate::compare::base::raw(b)
    {
        b.flags.remove(BufferFlags::READ_ONLY);
    }
    let old = b.file.replace(FileBinding {
        path: path.to_path_buf(),
        ..FileBinding::default()
    });
    b.dir = visit_dir(path);
    if let Some(old) = old {
        crate::image::file_moved(ed, buffer, &old.path, path);
    }
    name_after_path(ed, buffer, path);
    remember(cx, buffer, path);
}

fn name_after_path(ed: &mut Editor, buffer: BufferId, path: &Path) {
    ed.buffers.name_from_path(buffer, &name::file_name(path), path);
}

pub fn moved(cx: &mut Cx<'_>, from: &Path, to: &Path) {
    moves::MoveVisits::default().moved(cx, from, to);
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread creates and inspects its private file fixtures"
)]
pub(crate) mod tests {
    use super::*;
    use crate::server::tests::TestCore;

    pub(crate) fn with_file(name: &str, check: impl AsyncFnOnce(&TestCore, BufferId, &Path, &CancelToken)) {
        let dir = ned_platform::test_tools::Scratch::new(name).unwrap();
        let path = dir.join("file.txt");
        std::fs::write(&path, "saved\n").unwrap();
        let t = TestCore::new();
        let cancel = CancelToken::detached();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let b = find_noselect(&t.core, &path, &cancel).await.unwrap();
            check(&t, b, &path, &cancel).await;
        });
    }

    #[test]
    fn an_existing_pick_accepts_only_a_live_missing_file() {
        with_file("pick-draft", async |t, _, path, cancel| {
            let draft = path.with_file_name("draft.txt");
            assert!(find_existing(&t.core, &draft, cancel).await.is_err());
            let b = find_noselect(&t.core, &draft, cancel).await.unwrap();
            assert_eq!(find_existing(&t.core, &draft, cancel).await.unwrap(), b);
        });
    }

    #[test]
    fn a_replaced_hard_link_neither_matches_nor_hides_a_later_visit() {
        with_file("visit-links", async |t, b, path, cancel| {
            let twin = path.with_file_name("twin.txt");
            let other = path.with_file_name("other.txt");
            std::fs::hard_link(path, &twin).unwrap();
            std::fs::hard_link(path, &other).unwrap();
            let stat = t.core.services().vfs.stat(&twin).await.unwrap();
            let lookup = || showing(&t.core, &twin, Some(&stat), cancel);
            assert_eq!(lookup().await.unwrap(), Some(b));

            std::fs::remove_file(path).unwrap();
            std::fs::write(path, "replacement\n").unwrap();
            assert_eq!(lookup().await.unwrap(), None);

            let live = find_noselect(&t.core, &other, cancel).await.unwrap();
            assert_ne!(live, b);
            assert_eq!(lookup().await.unwrap(), Some(live));
        });
    }

    #[test]
    fn the_first_break_can_span_two_later_parts() {
        let (mut stream, first) = Stream::start(b"no break").unwrap();
        assert!(matches!(first, Part::First(_)));
        assert!(matches!(stream.next(b" yet\r", false), Some(Part::Pending)));
        assert!(matches!(stream.next(b"\nnext\r\n", true), Some(Part::More(..))));
        assert_eq!(stream.form.text_eol(), ned_text::Eol::CrLf);
    }

    #[test]
    fn a_cr_prefix_waits_for_lf_or_eof() {
        for (tail, expected) in [("\n", "a\rb\rc\rd\r\n"), ("", "a\nb\nc\nd\n")] {
            let (mut stream, first) = Stream::start(b"a\rb\rc\r").unwrap();
            assert!(matches!(first, Part::Pending));
            assert!(matches!(stream.next(b"d\r", false), Some(Part::Pending)));
            let Some(Part::First(text)) = stream.next(tail.as_bytes(), tail.is_empty()) else {
                panic!("expected the whole prefix");
            };
            assert_eq!(text, Text::from(expected));
            let bytes = crate::files::encoding::encode(&text, &stream.form.written_meta()).unwrap();
            assert_eq!(bytes.as_ref(), format!("a\rb\rc\rd\r{tail}").as_bytes());
            if !tail.is_empty() {
                let Some(Part::More(_, change)) = stream.next(b"end\n", true) else {
                    panic!("expected the rest of the file");
                };
                assert_eq!(change.len_before(), text.len());
            }
        }
    }

    #[test]
    fn a_deferred_prefix_uses_its_last_byte_to_classify_the_next_line_break() {
        use ned_text::Eol;

        for (head, middle, tail, eol) in [
            ("a\r", "\nb\r\nc\r\n", "\nlast\r\n", Eol::Lf),
            ("a\rb", "\r\nc\r", "\n", Eol::CrLf),
        ] {
            let (mut stream, first) = Stream::start(head.as_bytes()).unwrap();
            assert!(matches!(first, Part::Pending));
            let Some(Part::First(mut text)) = stream.next(middle.as_bytes(), false) else {
                panic!("expected the whole prefix");
            };
            let Some(Part::More(_, change)) = stream.next(tail.as_bytes(), true) else {
                panic!("expected the rest of the file");
            };
            change.apply(&mut text);

            let (bytes, _) = stream.form.encode(&text).unwrap();
            assert_eq!(bytes.as_ref(), format!("{head}{middle}{tail}").as_bytes());
            assert_eq!(stream.form.written_meta().eol, eol);
        }
    }

    #[test]
    fn conversion_waits_for_both_parts_of_a_streamed_file() {
        let dir = ned_platform::test_tools::Scratch::new("stream-eol").unwrap();
        let t = TestCore::new();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            for (name, first) in [("early", "a\r\nb\r\nc\r\nd\n"), ("late", "a\r\nb\r\nc\r\nd\r\n")] {
                let path = dir.join(name);
                let (mut stream, first) = Stream::start(first.as_bytes()).unwrap();
                let b = t.update(|cx| {
                    let b = visit(cx, &path).0;
                    show_part(cx, b, first, stream.form).unwrap();
                    b
                });
                let cancel = CancelToken::detached();
                let mut conversion =
                    std::pin::pin!(crate::files::encoding::set_encoding(&t.core, b, "CRLF", &cancel));
                assert!(futures_util::poll!(&mut conversion).is_pending());
                let tail = stream.next(b"last\n", true).unwrap();
                t.update(|cx| {
                    show_part(cx, b, tail, stream.form).unwrap();
                    finish_stream(cx, b, &path, None, stream.hasher.digest128()).unwrap();
                    complete_load(cx.editor(), b, Ok(()));
                });
                conversion.await.unwrap();
                t.read(|ed| {
                    let buffer = ed.buffers.get(b).unwrap();
                    assert_eq!(buffer.text().rope().to_string(), "a\r\nb\r\nc\r\nd\r\nlast\r\n");
                });
            }
        });
    }

    #[test]
    fn a_bad_exclusion_does_not_disable_the_good_ones() {
        use crate::option::{
            OptScope, Source,
            store::{SetRequest, set_now},
        };
        let t = TestCore::new();
        let rejected = t.update(|cx| {
            let option = cx.editor().reg.options.id("recent_files.exclude").unwrap();
            let request = |patterns: &[&str]| SetRequest {
                option,
                scope: OptScope::Global,
                source: Source::Session,
                value: Some(Value::List(patterns.iter().map(|s| Value::from(*s)).collect())),
            };
            set_now(cx, request(&["secret"])).unwrap();
            crate::option::store::start(
                cx,
                vec![request(&["secret", "["])],
                crate::option::store::Rollback::Each,
            )
            .unwrap()
        });
        assert!(rejected.result().is_err());
        t.update(|cx| assert!(excluded(cx.editor(), BufferId::default(), "secret.txt")));
    }

    #[test]
    #[expect(
        clippy::disallowed_types,
        reason = "the test thread creates a sparse file at the text limit"
    )]
    fn a_short_final_part_cannot_cross_the_text_limit() {
        let dir = ned_platform::test_tools::Scratch::new("stream-limit").unwrap();
        let path = dir.join("growing.txt");
        let t = TestCore::new();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let b = t.update(|cx| visit(cx, &path).0);
            let (mut stream, first) = Stream::start(b"first").unwrap();
            t.update(|cx| show_part(cx, b, first, stream.form)).unwrap();
            // Only read the last four bytes of a sparse file. The visit started below the limit.
            stream.read = MAX_TEXT_BYTES - 4;
            std::fs::File::create(&path)
                .unwrap()
                .set_len(MAX_TEXT_BYTES)
                .unwrap();
            let result = rest(&t.core, b, &path, None, stream, &CancelToken::never()).await;
            assert!(matches!(
                result,
                Err(CmdError::Failed {
                    kind: ErrorKind::TooLarge,
                    ..
                })
            ));
            t.read(|ed| {
                let buf = ed.buffers.get(b).unwrap();
                assert_eq!(buf.text(), &Text::from("first"));
                assert!(!buf.flags.contains(BufferFlags::LOADING));
            });
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_types,
        reason = "the test thread creates a sparse Git message"
    )]
    fn a_git_editor_reads_only_a_preview_of_a_large_diff_and_saves_the_message() {
        use std::io::Write as _;

        let dir = ned_platform::test_tools::Scratch::new("git-message").unwrap();
        let path = dir.join("COMMIT_EDITMSG");
        let marker = crate::edit_session::SCISSORS;
        let mut file = std::fs::File::create(&path).unwrap();
        writeln!(file, "原稿\n\n{marker}").unwrap();
        file.write_all(b"+caf\xe9\n").unwrap();
        file.set_len(230 << 20).unwrap();
        drop(file);
        let t = TestCore::new();
        let cancel = CancelToken::detached();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let (b, _) = find_unshown_for_edit(&t.core, &path, &cancel).await.unwrap();
            t.read(|ed| assert!(ed.buffers.get(b).unwrap().text().len() < 4 << 20));
            t.update(|cx| cx.edit(b).unwrap().insert(0, "café ").unwrap());
            crate::files::save::save(&t.core, b, &cancel).await.unwrap();
            let saved = std::fs::read(&path).unwrap();
            assert!(saved.starts_with(format!("café 原稿\n\n{marker}\n").as_bytes()));
        });
    }

    #[test]
    fn a_worktree_file_named_like_a_git_message_still_decodes_strictly() {
        let dir = ned_platform::test_tools::Scratch::new("worktree-message").unwrap();
        let path = dir.join("COMMIT_EDITMSG");
        std::fs::write(&path, b"caf\xe9\n").unwrap();
        let t = TestCore::new();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let (b, created) = find_unshown_owned(&t.core, &path, &CancelToken::never())
                .await
                .unwrap();
            assert!(created);
            t.read(|ed| assert!(ed.buffers.get(b).unwrap().flags.contains(BufferFlags::READ_ONLY)));
        });
    }

    #[test]
    fn the_home_directory_abbreviates_as_emacs_does() {
        let unix =
            |path: &str, home: Option<&str>| abbreviated(Path::new(path), home.map(Path::new), Style::Unix);
        let home = Some("/home/me");
        assert_eq!(unix("/home/me", home), "~", "the home directory itself");
        assert_eq!(unix("/home/me/", home), "~/");
        assert_eq!(unix("/home/me/src/a.rs", home), "~/src/a.rs");
        assert_eq!(
            unix("/home/meadow/a", home),
            "/home/meadow/a",
            "a name that only starts like it"
        );
        assert_eq!(unix("/etc/hosts", home), "/etc/hosts");
        assert_eq!(
            unix("/home/me/x", Some("/home/me/")),
            "~/x",
            "HOME with a trailing slash"
        );
        assert_eq!(unix("/home/me", Some("/home/me/")), "~");
        assert_eq!(unix("/x", Some("/")), "/x", "HOME at the root");
        assert_eq!(unix("/x", None), "/x");
        assert_eq!(unix("me/x", Some("me")), "me/x", "a relative HOME");
        let windows =
            |path: &str, home: &str| abbreviated(Path::new(path), Some(Path::new(home)), Style::Windows);
        assert_eq!(windows(r"C:\Users\me", r"C:\Users\me"), "~");
        assert_eq!(windows(r"C:\Users\me\x/al", r"c:\users\me"), "~/x/al");
        assert_eq!(windows(r"C:\Users\meadow\a", r"C:\Users\me"), "C:/Users/meadow/a");
        assert_eq!(windows("C:/x", "C:/"), "C:/x", "HOME at a drive's root");
    }

    #[test]
    fn names_in_a_hosts_text_belong_to_that_host() {
        let dir = Path::new("/ssh:h:/project");
        let resolve = |name: &str| resolve_in_text(dir, Path::new(name));
        assert_eq!(resolve("/etc/hosts"), Path::new("/ssh:h:/etc/hosts"));
        assert_eq!(resolve("~/src/a"), Path::new("/ssh:h:~/src/a"));
        assert_eq!(resolve("~"), Path::new("/ssh:h:~"));
        assert_eq!(resolve("~user/a"), Path::new("/ssh:h:/project/~user/a"));
        assert_eq!(resolve("src/a"), Path::new("/ssh:h:/project/src/a"));
        assert_eq!(resolve("/ssh:g:/x"), Path::new("/ssh:g:/x"));
        assert_eq!(
            resolve_path(dir, Path::new("/etc/hosts")),
            Path::new("/etc/hosts")
        );
    }

    #[test]
    fn a_visit_that_is_cancelled_leaves_the_file_to_the_one_that_joined_it() {
        let dir = ned_platform::test_tools::Scratch::new("visit-joined").unwrap();
        let t = TestCore::new();
        let local = tokio::task::LocalSet::new();
        local.block_on(&t.rt, async {
            for dropped in [false, true] {
                let path = dir.join(if dropped { "dropped.txt" } else { "cancelled.txt" });
                std::fs::write(&path, "saved\n").unwrap();
                let (cancel, never) = (CancelToken::detached(), CancelToken::never());
                let visiting = |t: &TestCore| t.read(|ed| ed.buffers.visiting(&path));
                let mut first = Box::pin(find_noselect(&t.core, &path, &cancel));
                std::future::poll_fn(|cx| {
                    assert!(first.as_mut().poll(cx).is_pending());
                    match visiting(&t) {
                        Some(_) => std::task::Poll::Ready(()),
                        None => std::task::Poll::Pending,
                    }
                })
                .await;
                let buffer = visiting(&t).unwrap();
                let mut second = Box::pin(find_noselect(&t.core, &path, &never));
                // Cancelling before the second caller joins would abort the only read.
                while t.read(|ed| waiting(ed, buffer)) < 2 {
                    assert!(futures_util::poll!(second.as_mut()).is_pending());
                    tokio::task::yield_now().await;
                }
                if dropped {
                    drop(first);
                } else {
                    cancel.cancel();
                    assert!(matches!(first.await, Err(CmdError::Cancelled)));
                }
                assert_eq!(second.await.unwrap(), buffer);
                t.read(|ed| {
                    let b = ed.buffers.get(buffer).unwrap();
                    assert_eq!(b.text(), &Text::from("saved\n"));
                    assert!(!b.flags.contains(BufferFlags::LOADING));
                });
            }
        });
    }

    #[test]
    fn leaving_a_loading_git_template_releases_it_for_the_next_session() {
        with_file("visit-template", async |t, other, path, cancel| {
            let path = path.with_file_name("COMMIT_EDITMSG");
            std::fs::write(&path, "Old\n# footer\n").unwrap();
            let view = t.read(|ed| ed.focused_view(ed.focused_frame().unwrap()).unwrap());
            let decode = t.hold(Prio::Interactive);
            let mut opening = Box::pin(find_shown_owned(&t.core, view, &path, cancel));
            std::future::poll_fn(|cx| {
                assert!(opening.as_mut().poll(cx).is_pending());
                t.read(|ed| ed.buffers.visiting(&path))
                    .map_or(std::task::Poll::Pending, std::task::Poll::Ready)
            })
            .await;
            t.update(|cx| cx.editor().show_buffer(view, other));
            drop(decode);
            assert!(matches!(opening.await, Err(CmdError::Cancelled)));
            assert_eq!(t.read(|ed| ed.buffers.visiting(&path)), None);
            assert_eq!(t.read(|ed| ed.views[view].buffer), other);
            std::fs::write(&path, "New\n# footer\n").unwrap();
            let (b, _, created) = find_shown_owned(&t.core, view, &path, cancel).await.unwrap();
            assert!(created);
            t.read(|ed| assert_eq!(ed.buffers.get(b).unwrap().text(), &Text::from("New\n# footer\n")));
            t.update(|cx| {
                cx.edit(b).unwrap().insert(0, "Draft: ").unwrap();
                cx.editor().show_buffer(view, other);
                close_unused(cx.editor(), b);
                assert_eq!(cx.editor().buffers.visiting(&path), Some(b));
            });
        });
    }

    #[test]
    fn a_cancelled_visit_nobody_joined_takes_its_buffer_away() {
        with_file("visit-alone", async |t, b, path, _| {
            t.update(|cx| cx.editor().kill_buffer(b));
            let cancel = CancelToken::detached();
            let mut visit = Box::pin(find_noselect(&t.core, path, &cancel));
            while t.read(|ed| ed.buffers.visiting(path)).is_none() {
                assert!(futures_util::poll!(visit.as_mut()).is_pending());
                tokio::task::yield_now().await;
            }
            cancel.cancel();
            assert!(matches!(visit.await, Err(CmdError::Cancelled)));
            assert_eq!(t.read(|ed| ed.buffers.visiting(path)), None);
        });
    }

    fn waiting(ed: &Editor, buffer: BufferId) -> usize {
        ed.buffers
            .get(buffer)
            .and_then(|b| b.ext.get::<Loading>())
            .map_or(0, |loading| loading.signal.receiver_count())
    }
}
