// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Edit sessions for `ned-edit` and `ned --wait`. A disconnect cancels the session
//! but preserves edits. Cancellation discards a session-created buffer still visiting the same file.
//! The `NED-EDITOR: OPEN` marker lets Git release its write lane during the wait
//! unless it holds `index.lock`.
//! When stderr is redirected, `NED-EDITOR: CANCELLED` tells ned's Git engine the user cancelled.

use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CallerId, CancelToken, ColumnUnit, FrameId, KeymapId, ModeId, UnitId, ViewId};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use tokio::sync::oneshot;

use crate::buffer::lifecycle::PLAIN;
use crate::command::args::cancellable;
use crate::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Invocation, StaticPlace,
};
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::event::bus::{Scope, Subscription};
use crate::event::hooks::HookErrors;
use crate::event::kinds::EventKind;
use crate::files::location::VisitPosition;
use crate::files::{conflict, save, sync, visit};
use crate::modal;
use crate::mode::{self, Detect, ModeDef, ModeKind, activate};
use crate::prompt::{self, Asker, notify};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::TaskScope;
use crate::runtime::waits::EntryGuard;
use crate::server;
use crate::value::{Callback, Handle, Value};
use crate::view::config::{self, WindowConfig};
use crate::view::display_rule::{DisplayAction, DisplayParams, display_unselected};
use crate::view::ops;
use crate::view::tab::TabId;

pub const MODE: &str = "opened-by-program";

pub const FINISH: &str = "edit_session.finish";

pub const CANCEL: &str = "edit_session.cancel";

pub const ENDED: &str = "edit_session.ended";

/// Git's message files, edited in text mode unless a mode claims them.
pub const MESSAGE_FILES: [&str; 9] = [
    "COMMIT_EDITMSG",
    "MERGE_MSG",
    "SQUASH_MSG",
    "TAG_EDITMSG",
    "NOTES_EDITMSG",
    "PULLREQ_EDITMSG",
    "MERGEREQ_EDITMSG",
    "BRANCH_DESCRIPTION",
    "EDIT_DESCRIPTION",
];

/// Git discards the text below this line when it reads the message back.
pub const SCISSORS: &str = "# ------------------------ >8 ------------------------";

/// Git writes the effective prefix (including core.commentChar=auto) into the template.
pub fn git_template_prefix(text: &ned_text::Text) -> Option<String> {
    for n in 0..text.line_count() {
        let line = text.slice(text.line_range(n)).to_cow();
        let cut = line
            .strip_suffix(&SCISSORS[1..])
            .filter(|p| p.bytes().all(|b| b.is_ascii_punctuation()));
        let prefix = cut.or_else(|| {
            line.split_once(" Please enter the commit message for your changes.")
                .or_else(|| line.split_once(" Write/edit the notes for the following object:"))
                .map(|(p, _)| p)
        });
        if let Some(prefix) = prefix.filter(|p| !p.is_empty() && !p.contains(char::is_whitespace)) {
            return Some(prefix.to_owned());
        }
    }
    None
}

pub fn git_comment_prefix(text: &ned_text::Text) -> String {
    git_template_prefix(text).unwrap_or_else(|| "#".to_owned())
}

/// A patch to stage must still be read in full and decoded strictly.
pub(crate) fn git_text(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| MESSAGE_FILES.contains(&name) || name == "git-rebase-todo")
}

const GIT_SCRIPTS: [&str; 3] = ["git-rebase-todo", "addp-hunk-edit.diff", "ADD_EDIT.patch"];

pub fn written_for_git(name: &str) -> bool {
    MESSAGE_FILES.contains(&name) || GIT_SCRIPTS.contains(&name)
}

const MESSAGE_MODE: &str = "text";

/// `ned-edit` exits with 0 on finish and 1 on cancellation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EditEnd {
    Finished,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Placement {
    /// With no open window the file waits in the parked frame.
    Selected,
    /// Open a window for `ned --wait` if none is available.
    Opened,
    /// Request a separate window without taking focus.
    Aside,
}

#[derive(Clone, Debug)]
pub struct EditSession {
    pub buffer: BufferId,
    pub caller: CallerId,
    pub config: WindowConfig,
}

/// The same message file can be reused by successive commits.
pub struct EditTarget {
    pub path: PathBuf,
    pub commit: Option<GitCommit>,
}

impl From<PathBuf> for EditTarget {
    fn from(path: PathBuf) -> Self {
        Self { path, commit: None }
    }
}

/// The index Git prepared for this edit, before other writes can change it.
#[derive(Clone, Debug)]
pub struct GitCommit {
    pub tree: String,
    /// Absent on an unborn branch.
    pub head: Option<String>,
    /// An external editor may not know how Git was invoked.
    pub amend: Option<bool>,
}

pub fn git_commit(ed: &Editor, buffer: BufferId) -> Option<&GitCommit> {
    session_ref(ed, buffer)?.commit.as_ref()
}

/// A client owns its place in the tab from the start of the visit, even while the file loads.
struct Layout {
    serial: u64,
    frame: FrameId,
    tab: TabId,
    config: WindowConfig,
    /// An older client left its layout to this visit. Even a failed visit must give it back.
    inherited: bool,
}

struct Running {
    buffer: BufferId,
    path: PathBuf,
    caller: CallerId,
    commit: Option<GitCommit>,
    /// Only the visit that created the surviving buffer may close it.
    created: bool,
    /// A clean buffer can still be the untouched template the program supplied.
    saved: Option<(ned_base::Version, u128)>,
    /// A late save or disconnect must not end a newer session on the same buffer.
    serial: u64,
    /// Stops a pending save if this session ends or the caller leaves.
    lifetime: CancelToken,
    reply: oneshot::Sender<EditEnd>,
}

#[derive(Default)]
struct Sessions {
    running: FxHashMap<BufferId, Running>,
    expected: FxHashMap<PathBuf, (ViewId, BufferId)>,
    layouts: Vec<Layout>,
    next_serial: u64,
}

/// Reserve the file for one caller, including while a hook delays the editor request.
pub fn expect_file(cx: &mut Cx<'_>, path: PathBuf, inv: &Invocation) -> Option<EntryGuard> {
    let sessions = cx.editor().ext.get_or_default::<Sessions>();
    let Entry::Vacant(slot) = sessions.expected.entry(path.clone()) else {
        return None;
    };
    slot.insert((inv.view, inv.buffer));
    Some(EntryGuard::new(cx, move |cx| {
        let sessions = cx.editor().ext.get_or_default::<Sessions>();
        sessions.expected.remove(&path);
    }))
}

/// Dropping the wait cancels a running session.
pub async fn wait(core: &AsyncCx, path: PathBuf, caller: CallerId) -> Result<EditEnd, CmdError> {
    wait_at(
        core,
        path,
        caller,
        None,
        Placement::Selected,
        &CancelToken::never(),
    )
    .await
}

/// On disconnect, `leaving` also stops the visit and closes its prompts.
pub async fn wait_at(
    core: &AsyncCx,
    target: impl Into<EditTarget>,
    caller: CallerId,
    at: Option<VisitPosition>,
    placement: Placement,
    leaving: &CancelToken,
) -> Result<EditEnd, CmdError> {
    let EditTarget { path, commit } = target.into();
    let path = ned_platform::fs::ssh::as_remote(&path);
    let (origin, mut guard) = reserve_window(core, &path, placement, leaving).await?;
    let serial = guard.serial;
    let visited = visit_for_session(core, origin, &path, placement, leaving).await;
    let (buffer, view, created) = match visited {
        Ok(visited) => visited,
        // Killing the buffer during loading cancels the session before it starts.
        Err(CmdError::Cancelled) if !leaving.is_cancelled() => {
            core.update(|cx| release_layout(cx.editor(), serial, None, true))?;
            guard.disarm();
            return Ok(EditEnd::Cancelled);
        }
        Err(err) => return Err(err),
    };
    leaving.check()?;
    let lifetime = CancelOnDrop(leaving.child());
    let ended = core.update(|cx| {
        prepare(cx, buffer, view, at);
        let file = cx.editor().buffers.get(buffer).and_then(|b| b.file.as_ref());
        let path = file.map_or_else(|| path.into_owned(), |file| file.path.clone());
        start(
            cx,
            buffer,
            EditTarget { path, commit },
            caller,
            serial,
            created,
            lifetime.0.clone(),
        )
    })?;
    guard.buffer = Some(buffer);
    // On disconnect, leave the guard armed so it cancels the session.
    let end = cancellable(leaving, ended).await?.unwrap_or(EditEnd::Cancelled);
    guard.disarm();
    Ok(end)
}

async fn reserve_window<'a>(
    core: &'a AsyncCx,
    path: &Path,
    placement: Placement,
    leaving: &CancelToken,
) -> Result<(ViewId, LeaveGuard<'a>), CmdError> {
    // With no window yet, refuse directories before opening one.
    let needs_window =
        placement == Placement::Opened && core.read(|r| server::main_frame(r.editor()).is_none())?;
    if needs_window {
        refuse_directory(core, path, leaving).await?;
    }
    leaving.check()?;
    let (view, serial, opening) = core.update(|cx| {
        let frame = if placement == Placement::Opened {
            server::client_frame(cx).map_err(|no_display| CmdError::user(no_display.to_string()))?
        } else {
            cx.editor()
                .focused_frame()
                .ok_or_else(|| CmdError::user("No frame to edit the file in"))?
        };
        let ed = cx.editor();
        ed.flush_all();
        let (origin, tab, config) = place(ed, frame, placement)?;
        let opening = if placement == Placement::Opened {
            ops::select(ed, origin)?;
            server::raise_if_unfocused(ed, frame);
            server::wait_for_window(ed, frame)
        } else {
            None
        };
        let sessions = ed.ext.get_or_default::<Sessions>();
        let serial = sessions.next_serial;
        sessions.next_serial += 1;
        sessions.layouts.push(Layout {
            serial,
            frame,
            tab,
            config,
            inherited: false,
        });
        Ok::<_, CmdError>((origin, serial, opening))
    })??;
    let guard = LeaveGuard {
        core,
        buffer: None,
        serial,
        armed: true,
    };
    if let Some(opening) = opening {
        cancellable(leaving, opening)
            .await?
            .map_err(|_| CmdError::user("Window creation ended"))?
            .map_err(|err| CmdError::user(err.to_string()))?;
    }
    if !needs_window {
        refuse_directory(core, path, leaving).await?;
    }
    Ok((view, guard))
}

async fn refuse_directory(core: &AsyncCx, path: &Path, leaving: &CancelToken) -> Result<(), CmdError> {
    if visit::is_directory(core, path, leaving).await? {
        return Err(CmdError::user(format!(
            "{} is a directory: an edit session edits a file",
            visit::shown(path)
        )));
    }
    Ok(())
}

fn place(
    ed: &Editor,
    frame: FrameId,
    placement: Placement,
) -> Result<(ViewId, TabId, WindowConfig), CmdError> {
    let missing = || CmdError::user("No window to edit the file in");
    let tab = ed.frames.get(frame).and_then(|f| f.tab()).ok_or_else(missing)?;
    let view = match placement {
        Placement::Opened => server::client_window(ed, frame).ok_or_else(missing)?,
        Placement::Selected | Placement::Aside => tab.selected,
    };
    Ok((view, tab.id, WindowConfig::of_tab(ed, tab)))
}

/// Only the last client in a tab restores its layout. An older client ending out of order
/// passes its place to the next one, including a client whose visit has yet to finish.
fn release_layout(ed: &mut Editor, serial: u64, file: Option<&Path>, restore: bool) {
    let Some(sessions) = ed.ext.get_mut::<Sessions>() else {
        return;
    };
    let Some(at) = sessions.layouts.iter().position(|layout| layout.serial == serial) else {
        return;
    };
    let ended = sessions.layouts.remove(at);
    let Ok(tab) = ended.tab.index(ed, ended.frame) else {
        return;
    };
    let next = ed.ext.get::<Sessions>().and_then(|s| {
        s.layouts.iter().position(|layout| {
            layout.serial > serial && layout.frame == ended.frame && layout.tab == ended.tab
        })
    });
    if let Some(next) = next {
        let layout = &mut ed.ext.get_or_default::<Sessions>().layouts[next];
        // Keep a layout the user chose between the two visits.
        if file.is_none_or(|path| {
            layout
                .config
                .windows_mut()
                .into_iter()
                .any(|window| window.file.as_deref() == Some(path))
        }) {
            layout.config = ended.config;
            layout.inherited = true;
        }
    } else if restore || ended.inherited {
        crate::view::tab::before_change_at(ed, ended.frame, tab);
        config::restore(ed, ended.frame, tab, &ended.config);
    }
}

/// Decide about a draft only after the visit has found its buffer, including through another name.
async fn visit_for_session(
    core: &AsyncCx,
    mut view: ViewId,
    path: &Path,
    placement: Placement,
    leaving: &CancelToken,
) -> Result<(BufferId, ViewId, bool), CmdError> {
    let moved_on = placement == Placement::Selected
        && core.read(|r| {
            let ed = r.editor();
            let selected = selected_window(ed).and_then(|v| ed.views.get(v).map(|view| (v, view.buffer)));
            ed.ext
                .get::<Sessions>()
                .and_then(|s| s.expected.get(path))
                .is_some_and(|&origin| selected != Some(origin))
        })?;
    let placement = if moved_on { Placement::Aside } else { placement };
    loop {
        let (buffer, created) = match placement {
            Placement::Selected | Placement::Opened => {
                let (buffer, shown, created) = visit::find_shown_owned(core, view, path, leaving).await?;
                view = shown;
                (buffer, created)
            }
            Placement::Aside => visit::find_unshown_for_edit(core, path, leaving).await?,
        };
        // Git rewrites COMMIT_EDITMSG for every commit, even if the buffer is still open.
        if !created && discard_existing(core, buffer, path, placement, leaving).await? {
            continue;
        }
        if placement == Placement::Aside {
            view = core
                .update(|cx| show_aside(cx, buffer, DisplayAction::Other, DisplayParams::PLAIN))?
                // The commit menu can reopen a hidden message if there is no room.
                .or_else(|| moved_on.then_some(view))
                .ok_or_else(|| {
                    CmdError::user(format!(
                        "No window can show {} for the edit session",
                        visit::shown(path)
                    ))
                })?;
        }
        return Ok((buffer, view, created));
    }
}

#[derive(PartialEq)]
struct ExistingVisit {
    path: PathBuf,
    /// The accepted version is absent during a conflict. Its two sides still identify the question.
    disk: Option<save::DiskVersion>,
    sides: conflict::Sides,
    modified: bool,
    raw: bool,
}

impl ExistingVisit {
    fn of(ed: &mut Editor, buffer: BufferId) -> Result<Self, CmdError> {
        ed.flush(buffer);
        let b = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?;
        if b.open_tx().is_some_and(|tx| !tx.is_empty()) {
            return Err(CmdError::Cancelled);
        }
        let file = b.file.as_ref().ok_or(CmdError::Cancelled)?;
        let sync = sync::state(ed, buffer).ok_or(CmdError::Cancelled)?;
        Ok(Self {
            path: file.path.clone(),
            disk: save::DiskVersion::synced(sync),
            sides: conflict::Sides::of(b, sync),
            modified: needs_save(ed, buffer),
            raw: sync.is_raw(),
        })
    }
}

/// An answer belongs to the same draft and disk change. A new edit or conflict needs a fresh decision.
async fn discard_existing(
    core: &AsyncCx,
    buffer: BufferId,
    path: &Path,
    placement: Placement,
    leaving: &CancelToken,
) -> Result<bool, CmdError> {
    let mut found = core.update(|cx| ExistingVisit::of(cx.editor(), buffer))??;
    loop {
        let changed = match save::DiskVersion::read(core, path, leaving).await {
            Ok(Some(now)) => found.disk.as_ref() != Some(&now) || (found.raw && git_text(path)),
            Ok(None) | Err(_) => false,
        };
        leaving.check()?;
        let discard = changed && (!found.modified || drop_edits(core, path, placement, leaving).await?);
        visit::check_binding(core, buffer, &found.path, path, leaving).await?;
        let current = core.update(|cx| {
            let ed = cx.editor();
            let current = ExistingVisit::of(ed, buffer)?;
            if current == found && discard {
                ed.kill_buffer(buffer);
            }
            Ok::<_, CmdError>(current)
        })??;
        if current == found {
            return Ok(discard);
        }
        found = current;
    }
}

/// An agent may ask while the user types elsewhere. A notification takes no keys.
async fn drop_edits(
    core: &AsyncCx,
    path: &Path,
    placement: Placement,
    leaving: &CancelToken,
) -> Result<bool, CmdError> {
    let cancel = CancelToken::detached();
    let _closes = CancelOnDrop(cancel.clone());
    let name = path.file_name().map_or_else(
        || ned_platform::path::shown(path).to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let question = format!("{name} changed on disk; drop your edits and read it again? ");
    if placement == Placement::Aside {
        let picked = notify::choose(core, question.trim_end(), &["drop", "keep"], leaving).await?;
        return Ok(picked == Some(0));
    }
    let Some(asker) = core.read(|r| Asker::focused(r.editor(), cancel))? else {
        return Ok(false);
    };
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(question),
    };
    let (answer, answered) = oneshot::channel();
    let task_core = core.clone();
    core.spawn(TaskScope::Detached, "edit-session-reread", async move {
        let yes = matches!(
            prompt::ask(&task_core, asker, &spec, None).await,
            Ok(ArgValue::Bool(true))
        );
        let _ = answer.send(yes);
    });
    Ok(cancellable(leaving, answered).await?.unwrap_or(false))
}

pub(crate) struct CancelOnDrop(pub(crate) CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Keep the selected window even if a display rule requests focus.
pub fn show_aside(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    action: DisplayAction,
    params: DisplayParams,
) -> Option<ViewId> {
    let selected = selected_window(cx.editor())?;
    display_unselected(cx, selected, buffer, action, params)
}

fn selected_window(ed: &Editor) -> Option<ViewId> {
    ops::selected(ed, ed.focused_frame()?)
}

fn prepare(cx: &mut Cx<'_>, buffer: BufferId, view: ViewId, at: Option<VisitPosition>) {
    let ed = cx.editor();
    let Some(b) = ed.buffers.get(buffer) else {
        return;
    };
    let message = b
        .file
        .as_ref()
        .and_then(|f| f.path.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| MESSAGE_FILES.contains(&n));
    let text = mode::named(ed, MESSAGE_MODE).filter(|_| message && b.major == PLAIN);
    if let Some(text) = text
        && let Err(err) = activate::set_major(cx, buffer, text)
    {
        cx.editor().message(format!("[ned][error] {err}"));
    }
    let ed = cx.editor();
    let state = modal::initial::initial_state(ed, buffer);
    if modal::current(ed, buffer) != Some(state)
        && let Err(err) = modal::enter(cx, buffer, state)
    {
        cx.editor().message(format!("[ned][error] {err}"));
    }
    if let Some(at) = at {
        at.apply(cx.editor(), view, buffer);
    }
}

/// The most recent file position requested in each window. The token stays with
/// the caller while a pop-out or pop-in changes its destination.
#[derive(Default)]
struct Jumps {
    next: u64,
    views: FxHashMap<ViewId, u64>,
}

pub struct PendingJump {
    token: u64,
    at: VisitPosition,
}

impl PendingJump {
    /// A later open in the same window supersedes even a jump whose reply is on its way.
    pub fn request(ed: &mut Editor, view: Option<ViewId>, at: Option<VisitPosition>) -> Option<Self> {
        let view = view?;
        let pending = ed.ext.get_or_default::<Jumps>();
        pending.views.remove(&view);
        let at = at?;
        pending.next += 1;
        let token = pending.next;
        pending.views.insert(view, token);
        Some(Self { token, at })
    }

    pub fn finish(self, ed: &mut Editor, buffer: Option<BufferId>) {
        let pending = ed.ext.get_or_default::<Jumps>();
        let Some(view) = pending
            .views
            .iter()
            .find_map(|(&view, &token)| (token == self.token).then_some(view))
        else {
            return;
        };
        pending.views.remove(&view);
        if let Some(buffer) = buffer {
            self.at.apply(ed, view, buffer);
        }
    }
}

pub(crate) fn move_jump(ed: &mut Editor, from: ViewId, to: ViewId) {
    if let Some(pending) = ed.ext.get_mut::<Jumps>() {
        pending.views.remove(&to);
        if let Some(token) = pending.views.remove(&from) {
            pending.views.insert(to, token);
        }
    }
}

/// Protocol positions use zero-based lines and UTF-16 columns, clamped to the text.
pub fn go_to(ed: &mut Editor, view: ViewId, buffer: BufferId, line: u32, col: u32) {
    ed.flush(buffer);
    let Some(text) = ed.buffers.get(buffer).map(|b| b.text().clone()) else {
        return;
    };
    let at = text.from_line_col(line, col, ColumnUnit::Utf16);
    crate::files::location::place(ed, view, buffer, at, None);
}

fn start(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    target: EditTarget,
    caller: CallerId,
    serial: u64,
    created: bool,
    lifetime: CancelToken,
) -> oneshot::Receiver<EditEnd> {
    if let Some(earlier) = take(cx.editor(), buffer, None) {
        release_layout(cx.editor(), earlier.serial, Some(&earlier.path), false);
        cancel_earlier(cx, earlier);
    }
    set_session_mode(cx, buffer, true);
    let (reply, ended) = oneshot::channel();
    let sessions = cx.editor().ext.get_or_default::<Sessions>();
    sessions.running.insert(
        buffer,
        Running {
            buffer,
            path: target.path,
            caller,
            commit: target.commit,
            created,
            saved: None,
            serial,
            lifetime,
            reply,
        },
    );
    cx.editor()
        .message("When done with a buffer, type \\<opened-by-program>\\[edit_session.finish]; to cancel, type \\[edit_session.cancel]");
    ended
}

/// The new session inherits the buffer and layout.
fn cancel_earlier(cx: &mut Cx<'_>, earlier: Running) {
    let buffer = earlier.buffer;
    let _ = earlier.reply.send(EditEnd::Cancelled);
    fire_ended(cx, buffer, EditEnd::Cancelled);
    cx.editor()
        .message("The earlier edit session of this buffer was cancelled");
}

fn take(ed: &mut Editor, buffer: BufferId, serial: Option<u64>) -> Option<Running> {
    let sessions = ed.ext.get_mut::<Sessions>()?;
    if let Some(serial) = serial
        && sessions.running.get(&buffer)?.serial != serial
    {
        return None;
    }
    let running = sessions.running.remove(&buffer)?;
    running.lifetime.cancel();
    Some(running)
}

fn set_session_mode(cx: &mut Cx<'_>, buffer: BufferId, on: bool) {
    let Some(mode) = mode::named(cx.editor(), MODE) else {
        return;
    };
    if let Err(err) = activate::set_minor(cx, buffer, mode, on, HookErrors::Report) {
        cx.editor().message(format!("[ned][error] {err}"));
    }
}

/// A modified buffer finishes only after its asynchronous save succeeds.
pub fn finish(cx: &mut Cx<'_>, buffer: BufferId, end: EditEnd) -> Result<(), CmdError> {
    if let Some(serial) = finish_or_save(cx, buffer, end)? {
        cx.spawn(TaskScope::Detached, "edit-session-save", move |core| {
            Box::pin(async move {
                if let Err(err) = save_then_conclude(&core, buffer, serial, &CancelToken::never()).await {
                    let _ = core.update(|cx| cx.editor().report_error(FINISH, &err));
                }
            })
        });
    }
    Ok(())
}

fn visits_original(ed: &Editor, session: &Running) -> bool {
    ed.buffers
        .get(session.buffer)
        .and_then(|b| b.file.as_ref())
        .is_some_and(|file| file.path == session.path)
}

/// After Save As or a rename, the caller would read the old file.
fn check_file(ed: &Editor, buffer: BufferId) -> Result<(), CmdError> {
    let session = session_ref(ed, buffer).ok_or(CmdError::Cancelled)?;
    if !visits_original(ed, session) {
        return Err(CmdError::user(format!(
            "This buffer no longer visits {}",
            visit::shown(&session.path)
        )));
    }
    Ok(())
}

fn finish_or_save(cx: &mut Cx<'_>, buffer: BufferId, end: EditEnd) -> Result<Option<u64>, CmdError> {
    let serial = serial_of(cx.editor(), buffer)?;
    if end == EditEnd::Finished {
        // A command can finish the session in the same segment that inserted its text.
        crate::edit::commit::commit_buffer(cx, buffer);
        check_file(cx.editor(), buffer)?;
        if needs_save(cx.editor(), buffer) {
            return Ok(Some(serial));
        }
    }
    if let Some(running) = take(cx.editor(), buffer, Some(serial)) {
        conclude(cx, running, end, Leaving::Kill);
    }
    Ok(None)
}

fn serial_of(ed: &Editor, buffer: BufferId) -> Result<u64, CmdError> {
    session_ref(ed, buffer)
        .map(|r| r.serial)
        .ok_or_else(|| CmdError::user("This buffer has no edit session"))
}

fn needs_save(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers.get(buffer).is_some_and(|b| {
        b.modified()
            || b.open_tx().is_some_and(|tx| !tx.is_empty())
            || b.ext.get::<sync::FileSync>().is_some_and(|s| s.meta_changed)
    })
}

async fn save_then_conclude(
    core: &AsyncCx,
    buffer: BufferId,
    serial: u64,
    cancel: &CancelToken,
) -> CmdResult {
    let Some((lifetime, path, version)) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let running = session_ref(ed, buffer)?;
        let version = ed.buffers.get(buffer)?.version();
        (running.serial == serial).then(|| (running.lifetime.clone(), running.path.clone(), version))
    })?
    else {
        return Ok(());
    };
    let mut guard = save::SaveGuard {
        path: &path,
        version,
        form: None,
        existed: None,
    };
    // Either the command or the session can stop preparation. Once a write
    // has started we still wait for it under the buffer's save lock.
    let stop = lifetime.child();
    let mut saving = std::pin::pin!(save::save_guarded(core, buffer, &stop, &mut guard));
    let saved = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            stop.cancel();
            saving.await
        }
        result = &mut saving => result,
    };
    core.update(|cx| {
        if lifetime.is_cancelled() {
            return Ok(());
        }
        let result = saved?;
        check_file(cx.editor(), buffer)?;
        let receipt = result.ok_or(CmdError::Cancelled)?;
        if let Some(running) = take(cx.editor(), buffer, Some(serial)) {
            // Leave the save in Messages, but let the commit report its own result.
            if receipt
                .path
                .file_name()
                .is_some_and(|name| name == "COMMIT_EDITMSG")
                && let Some(echo) = &receipt.echo
            {
                cx.editor().clear_echo_if(echo);
            }
            conclude(cx, running, EditEnd::Finished, Leaving::Kill);
        }
        Ok(())
    })?
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Leaving {
    Kill,
    Keep,
}

fn conclude(cx: &mut Cx<'_>, running: Running, end: EditEnd, leaving: Leaving) {
    let buffer = running.buffer;
    let alive = cx.editor().buffers.get(buffer).is_some();
    if alive {
        set_session_mode(cx, buffer, false);
    }
    let ed = cx.editor();
    release_layout(ed, running.serial, Some(&running.path), true);
    let keeps_changes = needs_save(ed, buffer);
    // Keep edits made during a save. Explicit cancellation discards them.
    let drops = leaving == Leaving::Kill && (end == EditEnd::Cancelled || !keeps_changes);
    if running.created && drops && visits_original(ed, &running) {
        ed.kill_buffer(buffer);
    }
    let _ = running.reply.send(end);
    fire_ended(cx, buffer, end);
}

fn fire_ended(cx: &mut Cx<'_>, buffer: BufferId, end: EditEnd) {
    let mut params = std::collections::BTreeMap::new();
    params.insert(Arc::from("finished"), Value::Bool(end == EditEnd::Finished));
    cx.emit(
        EventKind::Feature(Arc::from(ENDED)),
        Some(buffer),
        vec![Value::Map(Rc::new(params))],
    );
}

pub fn session_of(ed: &Editor, buffer: BufferId) -> Option<EditSession> {
    let sessions = ed.ext.get::<Sessions>()?;
    let running = sessions.running.get(&buffer)?;
    let layout = sessions.layouts.iter().find(|l| l.serial == running.serial)?;
    Some(EditSession {
        buffer,
        caller: running.caller,
        config: layout.config.clone(),
    })
}

fn session_ref(ed: &Editor, buffer: BufferId) -> Option<&Running> {
    ed.ext.get::<Sessions>()?.running.get(&buffer)
}

pub(crate) fn saving(ed: &Editor, buffer: BufferId, path: &Path) -> Option<u64> {
    let running = session_ref(ed, buffer)?;
    (running.path == path).then_some(running.serial)
}

pub(crate) fn saved(ed: &mut Editor, buffer: BufferId, serial: u64, version: ned_base::Version, hash: u128) {
    if let Some(sessions) = ed.ext.get_mut::<Sessions>()
        && let Some(running) = sessions.running.get_mut(&buffer)
        && running.serial == serial
    {
        running.saved = Some((version, hash));
    }
}

fn saved_original(ed: &Editor, running: &Running) -> bool {
    let (Some((version, hash)), Some(b)) = (running.saved, ed.buffers.get(running.buffer)) else {
        return false;
    };
    b.saved_version() == Some(version)
        && visits_original(ed, running)
        && !needs_save(ed, running.buffer)
        && sync::state(ed, running.buffer)
            .is_some_and(|sync| sync.conflict().is_none() && sync.fingerprint() == Some(hash))
}

/// Only an approved close can finish a saved edit. Internal replacements and redirects
/// leave the session for BufferKilled, which always cancels it.
pub fn kill_confirmed(cx: &mut Cx<'_>, buffer: BufferId) {
    crate::files::recover::release(cx, buffer);
    let ed = cx.editor();
    let finished = session_ref(ed, buffer).is_some_and(|r| saved_original(ed, r));
    ed.kill_buffer(buffer);
    if finished && let Some(running) = take(cx.editor(), buffer, None) {
        conclude(cx, running, EditEnd::Finished, Leaving::Keep);
    }
}

fn program(path: &Path) -> &'static str {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(written_for_git)
    {
        "Git"
    } else {
        "ned --wait"
    }
}

pub fn waiting_program(ed: &Editor, buffer: BufferId) -> Option<(u64, &'static str)> {
    let running = session_ref(ed, buffer)?;
    Some((running.serial, program(&running.path)))
}

pub fn waiting(ed: &Editor) -> Vec<(u64, String)> {
    let Some(sessions) = ed.ext.get::<Sessions>() else {
        return Vec::new();
    };
    let mut waiting = sessions
        .running
        .values()
        .map(|running| {
            let file = running.path.file_name().unwrap_or_default().to_string_lossy();
            let action = if saved_original(ed, running) {
                "finish"
            } else {
                "cancel"
            };
            (
                running.serial,
                format!(
                    "{} is waiting for {file}. This will {action} the edit.",
                    program(&running.path)
                ),
            )
        })
        .collect::<Vec<_>>();
    waiting.sort_unstable_by_key(|(serial, _)| *serial);
    waiting
}

/// Reply while the client connections are still open.
pub fn end_waits(cx: &mut Cx<'_>) {
    let Some(sessions) = cx.editor().ext.get::<Sessions>() else {
        return;
    };
    let buffers = sessions.running.keys().copied().collect::<Vec<_>>();
    for buffer in buffers {
        if let Some(running) = take(cx.editor(), buffer, None) {
            let end = if saved_original(cx.editor(), &running) {
                EditEnd::Finished
            } else {
                EditEnd::Cancelled
            };
            conclude(cx, running, end, Leaving::Keep);
        }
    }
}

struct LeaveGuard<'a> {
    core: &'a AsyncCx,
    buffer: Option<BufferId>,
    serial: u64,
    armed: bool,
}

impl LeaveGuard<'_> {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for LeaveGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (buffer, serial) = (self.buffer, self.serial);
        let leave = move |cx: &mut Cx<'_>| {
            if let Some(buffer) = buffer {
                if let Some(running) = take(cx.editor(), buffer, Some(serial)) {
                    cx.editor().message("The edit session's client went away");
                    conclude(cx, running, EditEnd::Cancelled, Leaving::Keep);
                }
            } else {
                release_layout(cx.editor(), serial, None, false);
            }
        };
        if self.core.update(leave).is_err() {
            self.core.services().core.apply("edit-session", leave);
        }
    }
}

fn finish_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let buffer = inv.buffer;
        if let Some(serial) = core.update(|cx| finish_or_save(cx, buffer, EditEnd::Finished))?? {
            save_then_conclude(&core, buffer, serial, &inv.cancel).await?;
        }
        Ok(())
    })
}

fn cancel_command(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    finish(cx, inv.buffer, EditEnd::Cancelled)
}

fn on_killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(buffer))) = args.first()
        && let Some(running) = take(cx.editor(), *buffer, None)
    {
        conclude(cx, running, EditEnd::Cancelled, Leaving::Keep);
    }
    Ok(Value::Nil)
}

fn session_mode() -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Edit")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(
            "A buffer an edit session waits for (`ned-edit`, `git commit`): \\<opened-by-program>\\[edit_session.finish] finishes, \\[edit_session.cancel] cancels.",
        ),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.mode(session_mode())?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["opened-by-program"]),
        FINISH,
        "Save the file and tell the program waiting on `ned --wait FILE` that editing is complete.",
        Handler::Async(finish_command),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["opened-by-program"]),
        CANCEL,
        "End the `ned --wait FILE` session without saving. The waiting program receives exit status 1.",
        Handler::Sync(cancel_command),
    ))?;
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferKilled,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(on_killed)),
        owner: reg.unit(),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tests::TestCore;
    use std::task::Poll;

    async fn open_visit<'a>(
        t: &'a TestCore,
        path: &Path,
    ) -> (BufferId, LocalBoxFuture<'a, Result<EditEnd, CmdError>>) {
        let next = t.read(|ed| ed.ext.get::<Sessions>().map_or(0, |s| s.next_serial));
        let mut request = Box::pin(wait(&t.core, path.to_owned(), CallerId::default()));
        let b = std::future::poll_fn(|cx| {
            assert!(request.as_mut().poll(cx).is_pending());
            t.read(|ed| {
                let b = ed.views[selected_window(ed).unwrap()].buffer;
                if serial_of(ed, b).ok() == Some(next) {
                    Poll::Ready(b)
                } else {
                    Poll::Pending
                }
            })
        })
        .await;
        (b, request)
    }

    async fn cancel_visit(t: &TestCore, path: &Path, b: BufferId, before: impl FnOnce(&mut Cx<'_>)) {
        let (opened, request) = open_visit(t, path).await;
        assert_eq!(opened, b);
        t.update(before);
        t.update(|cx| finish(cx, b, EditEnd::Cancelled)).unwrap();
        assert_eq!(request.await.unwrap(), EditEnd::Cancelled);
    }

    #[test]
    fn leaving_finishes_only_an_edit_saved_for_this_caller() {
        visit::tests::with_file("session-leave", async |t, b, path, _| {
            let (_, request) = open_visit(t, path).await;
            t.update(|cx| cx.edit(b).unwrap().insert(0, "mine ").unwrap());
            save::save(&t.core, b, &CancelToken::never()).await.unwrap();
            assert!(t.read(|ed| waiting(ed)[0].1.contains("ned --wait")));
            t.update(end_waits);
            assert_eq!(request.await.unwrap(), EditEnd::Finished);
            let (_, next) = open_visit(t, path).await;
            t.update(end_waits);
            assert_eq!(next.await.unwrap(), EditEnd::Cancelled);
        });
    }

    #[test]
    fn a_hex_save_finishes_only_the_session_that_was_waiting_for_it() {
        use ned_platform::fs::Bytes;

        for replace in [false, true] {
            visit::tests::with_file("session-hex", async |t, b, path, cancel| {
                let (_, first) = open_visit(t, path).await;
                let prefix = "line\n".repeat(65536);
                t.update(|cx| cx.edit(b).unwrap().insert(0, &prefix).unwrap());
                let source = t
                    .read(|ed| save::HexSource::of(ed.buffers.get(b).unwrap()))
                    .unwrap();
                let disk = t.read(|ed| save::DiskVersion::synced(sync::state(ed, b).unwrap()));
                let target = save::WriteTarget::synced(path, disk);
                let (turn, request) = target.lock(&t.core, cancel).await.unwrap();
                let data = Bytes::from(format!("{prefix}Saved\n"));
                let held = t.hold(ned_base::Prio::Interactive);
                let mut write = std::pin::pin!(save::write_hex(
                    &t.core,
                    path,
                    turn,
                    data.clone(),
                    request,
                    Some(source),
                ));
                assert!(futures_util::poll!(&mut write).is_pending());
                // Publication can finish while the pool still holds the undoable edit.
                save::writes_ended(&t.core).await.unwrap();
                assert_eq!(t.core.services().vfs.read(path).await.unwrap(), data);
                let replacement = replace.then(|| {
                    t.update(|cx| {
                        let next = serial_of(cx.editor(), b).unwrap() + 1;
                        start(
                            cx,
                            b,
                            path.to_owned().into(),
                            CallerId::default(),
                            next,
                            false,
                            cancel.child(),
                        )
                    })
                });
                drop(held);
                write.await.unwrap();
                assert!(!t.read(|ed| needs_save(ed, b)));
                if let Some(second) = replacement {
                    assert_eq!(first.await.unwrap(), EditEnd::Cancelled);
                    t.update(end_waits);
                    assert_eq!(second.await.unwrap(), EditEnd::Cancelled);
                } else {
                    assert!(t.read(|ed| saved_original(ed, session_ref(ed, b).unwrap())));
                    t.update(|cx| kill_confirmed(cx, b));
                    assert_eq!(first.await.unwrap(), EditEnd::Finished);
                }
            });
        }
    }

    #[test]
    fn cancelling_through_an_alias_leaves_the_existing_visit_alive() {
        visit::tests::with_file("session-alias", async |t, b, path, _| {
            let alias = path.with_extension("link");
            if !ned_platform::test_tools::symlink_or_skip(path, &alias) {
                return;
            }
            t.update(|cx| cx.edit(b).unwrap().insert(0, "mine ").unwrap());
            cancel_visit(t, &alias, b, |_| {}).await;
            assert_eq!(
                t.read(|ed| ed.buffers.get(b).unwrap().text().clone()),
                ned_text::Text::from("mine saved\n")
            );
        });
    }

    #[test]
    fn finishing_from_an_editing_command_saves_its_pending_text() {
        use crate::command::dispatch::{ResolvedCall, run_nested, run_outermost};
        use crate::registry::OwnerClass;

        fn edit_and_finish(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
            Box::pin(async move {
                let finish = core.update(|cx| {
                    cx.edit(inv.buffer).unwrap().insert(0, "mine ").unwrap();
                    cx.editor().reg.commands.id(FINISH).unwrap()
                })?;
                run_nested(&core, &inv, finish, inv.origin, None).await
            })
        }

        let t = TestCore::new();
        let dir = ned_platform::test_tools::Scratch::new("nested-finish").unwrap();
        let path = dir.join("message.txt");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let (_, request) = open_visit(&t, &path).await;
            let call = t.update(|cx| {
                let ed = cx.editor();
                let frame = ed.focused_frame().unwrap();
                let (view, ..) = place(ed, frame, Placement::Selected).unwrap();
                let unit = ed.units.open("editing");
                let name = "test.edit_and_finish";
                Registrar::new(ed, unit, OwnerClass::User)
                    .command(CommandDef::anywhere(
                        name,
                        "Edit and finish.",
                        Handler::Async(edit_and_finish),
                    ))
                    .unwrap();
                ResolvedCall::mouse(ed, name, None, frame, view).unwrap()
            });
            run_outermost(&t.core, call).await.unwrap();
            assert_eq!(request.await.unwrap(), EditEnd::Finished);
            assert_eq!(&*t.core.services().vfs.read(&path).await.unwrap(), b"mine ");
        });
    }

    #[test]
    fn a_save_completion_belongs_to_its_original_caller() {
        visit::tests::with_file("session-save", async |t, b, path, cancel| {
            let (_, result) = open_visit(t, path).await;
            let serial = t.read(|ed| serial_of(ed, b)).unwrap();
            t.update(|cx| cx.edit(b).unwrap().insert(0, "mine ").unwrap());
            let held = t.hold(ned_base::Prio::Io);
            let mut save = std::pin::pin!(save_then_conclude(&t.core, b, serial, cancel));
            assert!(futures_util::poll!(&mut save).is_pending());
            drop(held);
            let (_, _replacement) = open_visit(t, path).await;
            let newer = t.read(|ed| serial_of(ed, b)).unwrap();
            assert_ne!(newer, serial);
            assert_eq!(result.await.unwrap(), EditEnd::Cancelled);
            t.update(|cx| cx.edit(b).unwrap().insert(0, "replacement ").unwrap());
            save.await.unwrap();
            assert_eq!(t.read(|ed| serial_of(ed, b)).unwrap(), newer);
            assert_eq!(&*t.core.services().vfs.read(path).await.unwrap(), b"saved\n");
            t.read(|ed| {
                let buf = ed.buffers.get(b).unwrap();
                assert!(buf.modified());
                assert_eq!(buf.text(), &ned_text::Text::from("replacement mine saved\n"));
            });
        });
    }

    #[test]
    fn a_save_completion_belongs_only_to_a_connected_caller() {
        visit::tests::with_file("session-disconnect", async |t, b, path, cancel| {
            let (_, request) = open_visit(t, path).await;
            let serial = t.read(|ed| serial_of(ed, b)).unwrap();
            t.update(|cx| cx.edit(b).unwrap().insert(0, "mine ").unwrap());
            let held = t.hold(ned_base::Prio::Io);
            let mut save = std::pin::pin!(save_then_conclude(&t.core, b, serial, cancel));
            assert!(futures_util::poll!(&mut save).is_pending());
            drop(held);
            drop(request);
            t.update(|cx| cx.edit(b).unwrap().insert(0, "later ").unwrap());
            save.await.unwrap();
            assert_eq!(&*t.core.services().vfs.read(path).await.unwrap(), b"saved\n");
            assert!(t.read(|ed| ed.buffers.get(b).unwrap().modified()));
        });
    }

    fn shown(t: &TestCore) -> BufferId {
        t.read(|ed| ed.views[selected_window(ed).unwrap()].buffer)
    }

    fn disconnect(t: &TestCore, buffer: BufferId) {
        t.update(|cx| {
            let running = take(cx.editor(), buffer, None).unwrap();
            conclude(cx, running, EditEnd::Cancelled, Leaving::Keep);
        });
    }

    #[test]
    fn an_older_session_that_ends_leaves_the_newer_one_in_its_window() {
        let t = TestCore::new();
        let dir = ned_platform::test_tools::Scratch::new("session-order").unwrap();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            for disconnected in [true, false] {
                let original = shown(&t);
                let (a, first) = open_visit(&t, &dir.join("a.txt")).await;
                let (b, second) = open_visit(&t, &dir.join("b.txt")).await;
                let (c, third) = open_visit(&t, &dir.join("c.txt")).await;
                let end = |buffer| match disconnected {
                    true => disconnect(&t, buffer),
                    false => t.update(|cx| finish(cx, buffer, EditEnd::Cancelled)).unwrap(),
                };
                end(a);
                assert_eq!(first.await.unwrap(), EditEnd::Cancelled);
                assert_eq!(shown(&t), c, "the newest file stays in front of the user");
                end(c);
                third.await.unwrap();
                assert_eq!(shown(&t), b, "back to the session that still runs");
                end(b);
                second.await.unwrap();
                assert_eq!(shown(&t), original, "not to the file whose session ended first");
            }
        });
    }

    #[test]
    fn a_session_whose_buffer_was_saved_under_another_name_does_not_finish() {
        let t = TestCore::new();
        let dir = ned_platform::test_tools::Scratch::new("session-save-as").unwrap();
        let (original, copy) = (dir.join("original.txt"), dir.join("copy.txt"));
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let (b, mut request) = open_visit(&t, &original).await;
            t.update(|cx| cx.edit(b).unwrap().insert(0, "mine ").unwrap());
            let destination = t
                .read(|ed| Asker::focused(ed, CancelToken::never()))
                .map(|asker| save::write_path(&t.core, b, asker, copy.clone()).unwrap())
                .unwrap();
            save::save_as(&t.core, b, destination, &CancelToken::never())
                .await
                .unwrap();
            let err = t
                .update(|cx| finish(cx, b, EditEnd::Finished))
                .expect_err("the caller would read a file that was never saved");
            assert!(err.to_string().contains("original.txt"), "{err}");
            assert!(
                futures_util::poll!(&mut request).is_pending(),
                "the client still waits"
            );
            t.update(|cx| cx.edit(b).unwrap().insert(0, "more ").unwrap());
            let serial = t.read(|ed| serial_of(ed, b)).unwrap();
            let saved = save_then_conclude(&t.core, b, serial, &CancelToken::never()).await;
            assert!(saved.is_err(), "{saved:?}");
            assert_eq!(&*t.core.services().vfs.read(&copy).await.unwrap(), b"mine ");
            assert!(futures_util::poll!(&mut request).is_pending());
            t.update(|cx| finish(cx, b, EditEnd::Cancelled)).unwrap();
            assert_eq!(request.await.unwrap(), EditEnd::Cancelled);
            assert_eq!(
                t.read(|ed| ed.buffers.get(b).unwrap().text().clone()),
                ned_text::Text::from("more mine ")
            );
        });
    }
}
