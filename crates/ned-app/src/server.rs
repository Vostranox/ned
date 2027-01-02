// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Server process lifecycle. Restart and windowless client exit must secure recovery copies
//! before closing documents. `-Q` keeps no state and refuses restart with unsaved changes.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};

use futures_util::FutureExt;
use futures_util::future::{self, LocalBoxFuture};
use ned_api::server::ApiServer;
use ned_base::{BufferId, CancelToken, Cancelled, JobId, Prio, Version, trace};
use ned_core::AsyncCx;
use ned_core::buffer::lifecycle::{Unsaved, keep_all_unsaved};
use ned_core::command::{
    ArgSpec, ArgValue, Args, Choice, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation,
    SourceSpec, cancellable,
};
use ned_core::cx::Cx;
use ned_core::files::recover::{self, Predecessor};
use ned_core::files::save;
use ned_core::option::{OptScope, Provenance, store};
use ned_core::project::trust::stores_ready;
use ned_core::prompt::{self, Asker, ask_with_default};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::runtime::waits;
use ned_core::server::{self, End, EndRequest, StopApproval};
use ned_core::session::{self, doc::SessionDoc, recipe, record};
use ned_core::value::Value;
use ned_platform::autostart;
use ned_platform::cli_link::{self, Linked};
use ned_platform::dirs::{self as platform_dirs, Dirs};
use ned_platform::ipc::instance;
use ned_platform::path::{Style, expand_tilde_in, shown};
use ned_term::lifecycle::RunningCommand;

use crate::runtime;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Role {
    #[default]
    Window,
    /// The client supplies the first frame's options or terminal over the API.
    ClientFrame,
    /// Daemons stay persistent regardless of `server.persistent`.
    Daemon,
    /// `-Q` and `--safe` leave the primary socket free even when no other server is running.
    /// Closing the last window ends a secondary because `ned -c` reaches only the primary by default.
    Secondary,
}

impl Role {
    pub fn windowless(self) -> bool {
        matches!(self, Self::ClientFrame | Self::Daemon)
    }
}

static ROLE: OnceLock<Role> = OnceLock::new();

/// Set once before the core starts. The first role wins.
pub fn serve_as(role: Role) -> bool {
    ROLE.set(role).is_ok()
}

pub fn role() -> Role {
    ROLE.get().copied().unwrap_or_default()
}

/// Recovery directory, empty if no copies were written. Keep this out of child environments.
pub const RESTARTED_ENV: &str = "NED_RESTARTED";

/// Leave empty when no session was saved so the restart cannot load an older session.
pub const RESTARTED_SESSION_ENV: &str = "NED_RESTARTED_SESSION";

/// A guest's snapshot stamp, or zero if the guest has yet to record.
pub const RESTARTED_GUEST_ENV: &str = "NED_RESTARTED_GUEST";

/// The session or frame settings passed to a restart when the store has no new session.
pub const RESTARTED_FRAMES_ENV: &str = "NED_RESTARTED_FRAMES";

/// Clients still look for the socket in the original runtime directory even if the new display
/// changes `XDG_RUNTIME_DIR`.
pub const RESTARTED_RUNTIME_ENV: &str = "NED_RESTARTED_RUNTIME";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Kept {
    /// No frame, frames too large to carry, or `-Q`.
    #[default]
    Nothing,
    /// The session in the store or the guest's snapshot.
    Session,
    /// JSON for a session whose write failed or timed out. An empty session or one too
    /// large for the variable carries just its frame settings ([`SessionDoc::frames_only`]).
    Frames(String),
}

/// Larger variables can prevent startup. Windows allows 32,767 UTF-16 units including the name,
/// Linux 128 KiB.
const CARRIED_LIMIT: usize = if ned_platform::RUNNING_ON_WINDOWS {
    32_000
} else {
    128_000
};

impl Kept {
    /// The new process gets no file arguments, so carry the session if it could not be saved.
    pub fn frames_of(doc: &SessionDoc) -> Self {
        if doc.frames.is_empty() {
            return Self::Nothing;
        }
        Self::whole(doc)
            .or_else(|| serde_json::to_string(&doc.frames_only()).ok())
            .filter(|json| json.len() <= CARRIED_LIMIT)
            .map_or(Self::Nothing, Self::Frames)
    }

    fn whole(doc: &SessionDoc) -> Option<String> {
        (!doc.is_empty())
            .then(|| serde_json::to_string(doc).ok())
            .flatten()
            .filter(|json| json.len() <= CARRIED_LIMIT)
    }

    pub fn vars(&self) -> [(&'static str, &str); 2] {
        let (session, frames) = match self {
            Self::Nothing => ("", ""),
            Self::Session => ("1", ""),
            Self::Frames(json) => ("", json.as_str()),
        };
        [(RESTARTED_SESSION_ENV, session), (RESTARTED_FRAMES_ENV, frames)]
    }

    pub fn from_vars(session: &str, frames: String) -> Self {
        if session == "1" {
            Self::Session
        } else if frames.is_empty() {
            Self::Nothing
        } else {
            Self::Frames(frames)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Restarted {
    copies: Option<PathBuf>,
    kept: Kept,
    guest: Option<u64>,
}

static RESTARTED: OnceLock<Restarted> = OnceLock::new();

/// Record before the core starts, even if there are no copies.
pub fn restarted_from(copies: Option<PathBuf>, kept: Kept, guest: Option<u64>) {
    let _ = RESTARTED.set(Restarted { copies, kept, guest });
}

/// Even after the owner exits, a guest skips the owner's startup marker.
pub fn restarted_guest() -> bool {
    RESTARTED.get().is_some_and(|r| r.guest.is_some())
}

const DISPLAY_CHOICE: [&str; 3] = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"];

#[derive(Clone, Debug, Default)]
pub struct Restart {
    pub env: Vec<(String, String)>,
    pub recovered: Option<PathBuf>,
    pub kept: Kept,
    /// Keeps the guest's lock until the replacement can take it.
    pub guest: Option<Arc<record::Guest>>,
    /// Keeps guest checkpoints out of the owner's restart.
    pub checkpoint: Option<autostart::Primary>,
}

impl Restart {
    /// Hand the session locks to the replacement after the core ends. A final save that completed
    /// during shutdown takes precedence over the smaller session carried in the environment.
    pub fn session_handoff(&mut self, owners: &mut Vec<autostart::Primary>) -> Option<u64> {
        owners.extend(self.checkpoint.take());
        let guest = self.guest.take()?;
        if guest.saved_at_exit() {
            self.kept = Kept::Session;
        }
        Some(guest.handoff().map_or(0, |(stamp, lock)| {
            owners.push(lock);
            stamp
        }))
    }

    /// Drop display variables absent from the client's environment so a stale `WAYLAND_DISPLAY`
    /// cannot override the requested X11 display.
    pub fn dropped(&self) -> Vec<&'static str> {
        if self.env.is_empty() {
            return Vec::new();
        }
        DISPLAY_CHOICE
            .into_iter()
            .filter(|name| !self.env.iter().any(|(set, _)| set == name))
            .collect()
    }
}

static RESTART: Mutex<Option<Restart>> = Mutex::new(None);

pub(crate) fn request_restart(restart: Restart) {
    if let Ok(mut slot) = RESTART.lock() {
        *slot = Some(restart);
    }
}

pub fn take_restart() -> Option<Restart> {
    RESTART.lock().ok()?.take()
}

#[derive(Debug, Default)]
pub(crate) struct Ending {
    pub(crate) asked: bool,
    /// The step that closed the documents checked the recovery copies.
    pub(crate) recovered: bool,
    pub(crate) restart: Option<Restart>,
}

/// Restore into the frame focused now, even if clients open others first.
/// Request the session document before stores load or the recorder may see an empty session.
pub(crate) fn at_start(cx: &mut Cx<'_>) {
    session::restore::starts_in_focused_frame(cx.editor());
    if let Some(restarted) = RESTARTED.get() {
        if let Some(stamp) = restarted.guest {
            cx.editor().ext.insert(record::ResumedGuest(stamp));
        }
        cx.editor().ext.insert(Predecessor(restarted.copies.clone()));
        let _ = cx.services().store.document::<SessionDoc>(session::doc::DOC);
        // Even a daemon must reopen the windows it had before the restart.
        session::restore::reopen_frames(cx.editor());
    }
    cx.editor().ext.insert(EndRequest(Rc::new(end)));
    cx.editor()
        .ext
        .insert(ned_api::methods::frame::RestartWarning(|core| {
            Box::pin(async move {
                let (work, uncertain) = work_to_stop(&core, true).await?;
                Ok((stop_notice(&work, uncertain), work))
            })
        }));
    match role() {
        Role::Window => {}
        Role::ClientFrame => server::start_windowless(cx),
        Role::Daemon => server::serve_as_daemon(cx),
        Role::Secondary => server::serve_as_secondary(cx.editor()),
    }
}

fn end(cx: &mut Cx<'_>, how: End) {
    if cx.editor().ending() {
        return;
    }
    match how {
        End::SessionEnding(reply) => {
            cx.spawn(TaskScope::Detached, "session end", move |core| {
                Box::pin(async move {
                    let can_cancel = reply.is_some();
                    if let Err(err) = end_session(&core, reply).await {
                        if can_cancel {
                            let _ = core
                                .update(|cx| cx.editor().message_literal(format!("Logout cancelled: {err}")));
                        }
                        tracing::error!(target: "ned_app", "{err}");
                    }
                })
            });
            return;
        }
        End::Unasked(why) => {
            tracing::warn!(target: "ned_app", "ending without questions: {why}");
            // The index side needs a draft before leave closes edits and the exit sequence takes copies.
            let ed = cx.editor();
            let unsaved = keep_all_unsaved(ed);
            if ed.bare() && !unsaved.is_empty() {
                tracing::warn!(target: "ned_app", count = unsaved.len(), "-Q keeps no recovery copies");
            }
        }
        End::Exit(cancel) => {
            cx.spawn(TaskScope::Detached, "server.exit", move |core| {
                Box::pin(async move { end_with_copies(&core, &cancel, None).await })
            });
            return;
        }
        End::Restart { id, cancel, approved } => {
            // Give keys already in this batch a turn before the final check, even with no copies.
            let check = RestartCheck::capture(cx.editor(), approved);
            cx.spawn(TaskScope::Detached, "server.restart", move |core| {
                Box::pin(async move { end_with_copies(&core, &cancel, Some((id, check))).await })
            });
            return;
        }
    }
    if let Err(err) = runtime::leave(cx) {
        tracing::error!(target: "ned_app", "cannot end the server: {err}");
        server::exit_declined(cx);
    }
}

/// A restart can only close unsaved work covered by its original request.
struct RestartCheck {
    approved: Option<StopApproval>,
    before: Vec<Unsaved>,
    scratch: KeptScratch,
    drafts: Vec<(BufferId, serde_json::Value)>,
}

impl RestartCheck {
    fn capture(ed: &mut ned_core::Editor, approved: Option<StopApproval>) -> Self {
        Self {
            approved,
            before: keep_all_unsaved(ed),
            scratch: kept_scratch(ed),
            drafts: agent_drafts(ed),
        }
    }
}

/// Scratch text the restart must verify in its session, and the versions it covers.
type KeptScratch = Vec<(BufferId, Version)>;

fn kept_scratch(ed: &ned_core::editor::Editor) -> KeptScratch {
    ed.buffers
        .iter()
        .filter(|(id, b)| b.unsaved_scratch() || recipe::keeps_scratch_text(ed, *id))
        .map(|(id, b)| (id, b.version()))
        .collect()
}

/// Compare the recipe data. The transcript advances the buffer version even with the same draft.
fn agent_drafts(ed: &mut ned_core::Editor) -> Vec<(BufferId, serde_json::Value)> {
    let threads: Vec<_> = ed
        .buffers
        .iter()
        .filter(|(_, b)| &*b.props.kind == ned_core::buffer::kind::AGENT)
        .map(|(id, _)| id)
        .collect();
    threads
        .into_iter()
        .filter_map(|id| Some((id, recipe::agent_draft(ed, id)?)))
        .collect()
}

/// Give the session a full write deadline before shutdown. Verify irreplaceable notes and drafts.
async fn secure_session(
    core: &AsyncCx,
    cancel: &CancelToken,
    check: &RestartCheck,
) -> Result<Kept, CmdError> {
    cancel.check()?;
    let limit = runtime::EXIT_DEADLINE;
    let mut doc = SessionDoc::default();
    let save = tokio::time::timeout(limit, record::save_into(core, None, &mut doc));
    let result = cancellable(cancel, save).await?.unwrap_or_else(|_| {
        Err(CmdError::user(format!(
            "Session save took longer than {} ms",
            limit.as_millis()
        )))
    });
    let kept = match result {
        Ok(true) => Kept::Session,
        _ if check.scratch.is_empty() && check.drafts.is_empty() => return Ok(Kept::Nothing),
        Err(err) if !check.scratch.is_empty() => return Err(err),
        Ok(false) if !check.scratch.is_empty() => {
            // Before the recorder starts, the replacement can still receive the whole session.
            Kept::Frames(Kept::whole(&doc).ok_or_else(|| CmdError::user("Restart would lose scratch text"))?)
        }
        _ => Kept::Frames(
            Kept::whole(&doc).ok_or_else(|| CmdError::user("Restart would lose an agent draft"))?,
        ),
    };
    // A recipe can omit notes or return old text.
    core.update(|cx| {
        let ed = cx.editor();
        for (id, draft) in &check.drafts {
            let buffer = ed.buffers.get(*id).ok_or_else(|| CmdError::user(CHANGED))?;
            if doc
                .entry(buffer.name())
                .is_none_or(|entry| entry.kind != ned_core::buffer::kind::AGENT || entry.data != *draft)
            {
                return Err(CmdError::user("Restart would lose an agent draft"));
            }
        }
        for &(id, version) in &check.scratch {
            ed.flush(id);
            let Some(buffer) = ed.buffers.get(id).filter(|b| b.version() == version) else {
                return Err(CmdError::user(CHANGED));
            };
            let saved = doc
                .entry(buffer.name())
                .filter(|entry| entry.kind == recipe::SCRATCH)
                .and_then(|entry| recipe::text_field(&entry.data, "text"));
            let text = buffer.recovery_text();
            let matches = saved.is_some_and(|s| {
                text.chunks(0..text.len())
                    .try_fold(s, |rest, chunk| rest.strip_prefix(chunk))
                    == Some("")
            });
            if !matches {
                return Err(CmdError::user("Restart would lose scratch text"));
            }
        }
        Ok(kept)
    })?
}

/// AppKit can still cancel logout. Windows has already committed to ending the session.
async fn end_session(core: &AsyncCx, reply: Option<std::sync::mpsc::SyncSender<()>>) -> CmdResult {
    let waited = tokio::time::timeout(runtime::EXIT_DEADLINE / 4, save::writes_ended(core)).await;
    if reply.is_some() && !matches!(waited, Ok(Ok(()))) {
        return Err(core.read(|r| {
            let name = save::writing_buffer(r.editor()).unwrap_or("a file");
            CmdError::user(format!("Still saving {name}"))
        })?);
    }
    let before = core.update(|cx| keep_all_unsaved(cx.editor()))?;
    let bare = bare(core);
    if reply.is_some()
        && let Some(name) = unrecoverable_buffer(core, bare)?
    {
        let why = if bare {
            "-Q keeps no recovery copies"
        } else {
            "hex edits cannot be recovered"
        };
        return Err(CmdError::user(format!("Save or close {name} first: {why}")));
    }
    let copied = if bare {
        before.is_empty()
    } else {
        match recover::write_now(
            core,
            ned_display::msg::SESSION_END_LIMIT / 2,
            &CancelToken::never(),
        )
        .await
        {
            Ok(_) => true,
            Err(err) if reply.is_some() => return Err(err),
            Err(err) => {
                tracing::error!(target: "ned_app", "{err}");
                false
            }
        }
    };
    core.update(|cx| {
        if cx.editor().ending() {
            return Ok(());
        }
        let covered = copied && runtime::ready_to_leave(cx.editor(), &before);
        // A timed-out delegate drops its receiver. A late copy must leave the editor running.
        if let Some(reply) = reply {
            if !covered {
                return Err(CmdError::user("Buffers changed while saving recovery copies"));
            }
            if reply.try_send(()).is_err() {
                return Err(CmdError::user("Saving recovery copies took too long"));
            }
        }
        runtime::leave(cx)?;
        cx.editor().ext.get_or_default::<Ending>().recovered = covered;
        Ok(())
    })?
}

fn unrecoverable_buffer(core: &AsyncCx, bare: bool) -> Result<Option<Arc<str>>, CmdError> {
    Ok(core.read(|r| {
        r.editor().buffers.iter().find_map(|(_, b)| {
            let blocked = if bare {
                b.unsaved_file() || b.unsaved_scratch()
            } else {
                b.is_hex() && b.unsaved_file()
            };
            blocked.then(|| Arc::clone(b.name()))
        })
    })?)
}

const CHANGED: &str = "Buffers changed. Try restarting again";

/// A stopped restart still owns its write until this task finishes.
async fn end_with_copies(core: &AsyncCx, cancel: &CancelToken, mut restart: Option<(u64, RestartCheck)>) {
    let prepared = AssertUnwindSafe(async {
        let prepared = prepare(core, cancel, restart.as_ref().map(|(_, check)| check)).await?;
        // Restore and the writes can both yield to new work. Make this the last wait before commit.
        if let Some((_, check)) = &mut restart
            && let Some(approved) = check.approved.take()
        {
            cancel.check()?;
            // A parked editor cannot take an answer. Send a changed offer back to the launcher.
            let asker = if core.read(|r| server::display_missing(r.editor()).is_some())? {
                None
            } else {
                Asker::for_task(core, cancel.clone())?
            };
            check.approved = prompt::exit_questions(confirm_stop(core, asker, true, approved)).await?;
            if check.approved.is_none() {
                return Err(CmdError::Cancelled);
            }
        }
        Ok::<_, CmdError>(prepared)
    })
    .catch_unwind()
    .await
    .unwrap_or_else(|panic| Err(CmdError::Internal(trace::report(&*panic))));
    let _ = core.update(|cx| {
        if let Some((id, check)) = restart {
            server::commit_restart(cx, id, |cx, env| {
                let prepared = prepared?;
                if kept_scratch(cx.editor()) != check.scratch || agent_drafts(cx.editor()) != check.drafts {
                    return Err(CmdError::user(CHANGED));
                }
                if let Some(approved) = &check.approved
                    && (!jobs_covered(core, cx.editor(), approved)
                        || ned_agents::hub::active_turns(cx.editor())
                            .iter()
                            .any(|turn| !approved.turns.contains(turn)))
                {
                    return Err(work_changed());
                }
                commit(cx, Some(env), prepared)
            });
        } else {
            server::finish_exit(cx, |cx| commit(cx, None, prepared?));
        }
    });
}

/// A save can change which revision counts as unsaved, even when the buffer looks clean now.
async fn prepare(
    core: &AsyncCx,
    cancel: &CancelToken,
    restarting: Option<&RestartCheck>,
) -> Result<(Vec<Unsaved>, Option<PathBuf>, Restart), CmdError> {
    cancellable(cancel, save::writes_ended(core)).await??;
    let now = core.update(|cx| keep_all_unsaved(cx.editor()))?;
    let bare = bare(core);
    let mut restart = Restart::default();
    if let Some(check) = restarting {
        if now
            .iter()
            .any(|doc| (doc.file.is_none() && !doc.scratch) || !check.before.contains(doc))
        {
            return Err(CmdError::user(CHANGED));
        }
        // Only a running owner recorder can choose the shared session for restart.
        let recording = !bare && core.read(|r| record::started(r.editor()))?;
        if recording && !core.read(|r| record::is_guest(r.editor()))? {
            restart.checkpoint = cancellable(cancel, record::checkpoint(core)).await??;
        }
        if bare && !check.drafts.is_empty() {
            return Err(CmdError::user("Restart would lose an agent draft"));
        }
        if bare && !check.scratch.is_empty() {
            return Err(CmdError::user("Restart would lose scratch text"));
        }
        if recording || !check.scratch.is_empty() || !check.drafts.is_empty() {
            restart.kept = secure_session(core, cancel, check).await?;
        }
    }
    if now.is_empty() || (restarting.is_some() && now.iter().all(|doc| doc.scratch)) {
        return Ok((now, None, restart));
    }
    if bare {
        let names = core.read(|r| {
            r.editor()
                .buffers
                .iter()
                .filter(|(_, b)| b.unsaved_file() || b.unsaved_scratch())
                .map(|(_, b)| b.name().as_ref())
                .collect::<Vec<_>>()
                .join(", ")
        })?;
        return Err(CmdError::user(format!(
            "Save or close {names} first: -Q keeps no recovery copies"
        )));
    }
    if unrecoverable_buffer(core, bare)?.is_some() {
        return Err(CmdError::user("Save or close hex views before exiting"));
    }
    let copies = if restarting.is_some() {
        write_recovery_copies(core, cancel).await?
    } else {
        recover::write_for_client(core, runtime::EXIT_DEADLINE, cancel, false).await?
    };
    cancellable(cancel, save::writes_ended(core)).await??;
    Ok((now, copies, restart))
}

async fn write_recovery_copies(core: &AsyncCx, cancel: &CancelToken) -> Result<Option<PathBuf>, CmdError> {
    cancel.check()?;
    let _activity = ned_core::redisplay::modeline::running(core, "server.restart", "Save recovery copies")?;
    core.update(|cx| {
        let ed = cx.editor();
        // A waiting request can consume the quit key first.
        let elsewhere = ed.focused_frame().is_some_and(|frame| waits::reaches(ed, frame));
        ed.message(if elsewhere {
            "Saving recovery copies…"
        } else {
            "Saving recovery copies… \\[keyboard.quit_dwim] stops restart"
        });
    })?;
    recover::write_for_client(core, runtime::EXIT_DEADLINE, cancel, true).await
}

/// Check the copies and close input and edits in one turn.
fn commit(
    cx: &mut Cx<'_>,
    env: Option<Vec<(String, String)>>,
    (before, recovered, restart): (Vec<Unsaved>, Option<PathBuf>, Restart),
) -> CmdResult {
    if !runtime::ready_to_leave(cx.editor(), &before) {
        return Err(CmdError::user(match (env.is_some(), recovered.is_some()) {
            (false, _) => "Buffers changed while saving recovery copies. Try exiting again",
            (true, true) => "Buffers changed while saving recovery copies. Try restarting again",
            (true, false) => CHANGED,
        }));
    }
    let action = if env.is_some() { "restarting" } else { "exiting" };
    server::check_list_edits(cx.editor(), action)?;
    runtime::leave(cx)?;
    let ending = cx.editor().ext.get_or_default::<Ending>();
    ending.recovered = true;
    ending.restart = env.map(|env| Restart {
        env,
        recovered,
        ..restart
    });
    Ok(())
}

pub(crate) async fn after_start(core: AsyncCx, restoring: Option<record::Paused>) {
    stores_ready(&core).await;
    if !primary(&core).await && role().windowless() {
        return;
    }
    if bare(&core) {
        let _ = core.update(|cx| session::restore::startup_over(cx.editor()));
        return;
    }
    let startup_over = || core.update(|cx| session::restore::startup_over(cx.editor()));
    match RESTARTED.get() {
        Some(restarted) => {
            restore_restarted(&core, restarted, restoring).await;
            let _ = startup_over();
            // Include any copy the restart could not restore.
            recover::at_startup(&core).await;
        }
        None => {
            // `startup.idle` starts the recorder too: whichever comes second waits for its restore.
            let restore = async {
                record::start(&core).await;
                drop(restoring);
                let _ = startup_over();
            };
            // Report recovery copies without waiting for slow files.
            future::join(restore, recover::at_startup(&core)).await;
        }
    }
}

pub(crate) fn bare(core: &AsyncCx) -> bool {
    core.read(|r| r.editor().bare()).unwrap_or(false)
}

/// A window can keep working without its listener. A windowless start would be unreachable.
async fn primary(core: &AsyncCx) -> bool {
    let instance = match api_server(core).await {
        Some(api) => api.ready().await.map(|endpoint| endpoint.instance),
        None if role().windowless() => Err("the editor has no API server".to_owned()),
        // Embedded editors without a server have no instance to claim.
        None => return true,
    };
    core.update(|cx| listener_ready(cx, role(), instance))
        .unwrap_or(false)
}

fn listener_ready(cx: &mut Cx<'_>, role: Role, instance: Result<String, String>) -> bool {
    match instance {
        Ok(name) if name == instance::PRIMARY => {
            // A restart restores its own frames, possibly an intentionally parked session.
            if role == Role::ClientFrame && RESTARTED.get().is_none() {
                wait_for_client_frame(cx);
            }
            true
        }
        Ok(name) => {
            if role.windowless() {
                tracing::warn!(target: "ned_app", "another ned server runs; this server ({name}) ends");
                server::end(cx, End::Unasked("another ned server runs"));
            } else {
                server::serve_as_secondary(cx.editor());
            }
            false
        }
        Err(why) => {
            cx.editor().message(format!("ned-api does not listen: {why}"));
            if role.windowless() {
                server::end(cx, End::Unasked("ned-api could not listen"));
            } else {
                // Nobody could reach it once its last window parks.
                server::serve_as_secondary(cx.editor());
            }
            false
        }
    }
}

/// Start the deadline only once the client can connect. It may die before asking for its window.
fn wait_for_client_frame(cx: &mut Cx<'_>) {
    let wait = cx.services().clock.sleep(autostart::START_LIMIT);
    cx.spawn(TaskScope::Detached, "first client frame", move |core| {
        Box::pin(async move {
            wait.await;
            let _ = core.update(|cx| {
                let ed = cx.editor();
                let leaving = server::restart_underway(ed) || server::exiting(ed);
                if server::awaiting_first_window(ed) && !leaving {
                    server::end(cx, End::Unasked("no client window opened"));
                }
            });
        })
    });
}

/// This task can run before `startup.idle` starts the listener. Wait for that turn before
/// assuming the window has no server and treating it as primary.
async fn api_server(core: &AsyncCx) -> Option<ApiServer> {
    let known = || core.read(|r| ned_api::server::server(r.editor())).ok().flatten();
    if let Some(api) = known() {
        return Some(api);
    }
    core.idle().await;
    known()
}

/// Hold `restoring` until unsaved text is back. An earlier restart would see clean buffers
/// and leave the copies behind.
async fn restore_restarted(core: &AsyncCx, restarted: &Restarted, restoring: Option<record::Paused>) {
    // Only this restart's copies belong to its session, even when there are none.
    let unsaved = session::restore::expect_unsaved_text(core);
    record::start(core).await;
    if restarted.guest.is_none()
        && let Ok(Some(dirs)) = core.read(|r| r.editor().ext.get::<Dirs>().cloned())
    {
        let _ = core
            .services()
            .cpu
            .run(Prio::Io, CancelToken::never(), move |_| {
                autostart::Primary::finish_checkpoint(&dirs);
            })
            .await;
    }
    let failures = match (&restarted.kept, restarted.guest) {
        (Kept::Session, Some(_)) => match record::resumed_session(core) {
            Ok(doc) => restore_failures(core, &doc).await,
            Err(err) => vec![err.to_string()],
        },
        (Kept::Session, None) => restore_session(core).await,
        (Kept::Frames(json), _) => restore_frames(core, json).await,
        (Kept::Nothing, _) => Vec::new(),
    };
    let restored = match &restarted.copies {
        Some(dir) => recover::restore_all(core, dir).await,
        None => 0,
    };
    drop(unsaved);
    drop(restoring);
    let text = restart_summary(restored, &failures);
    let _ = core.update(|cx| {
        cx.editor().message(text);
        session::restore::load_parked_files(cx);
    });
}

fn restart_summary(restored: usize, failures: &[String]) -> String {
    let name = ned_platform::PRODUCT_NAME;
    let mut text = format!("{name} restarted");
    if restored > 0 {
        text.push_str(&format!(", recovered {restored} unsaved buffer(s)"));
    }
    if !failures.is_empty() {
        text.push_str(&format!(". Could not restore {}", failures.join(", ")));
    }
    text
}

async fn restore_frames(core: &AsyncCx, json: &str) -> Vec<String> {
    let doc: SessionDoc = match serde_json::from_str(json) {
        Ok(doc) => doc,
        Err(err) => return vec![format!("Cannot read saved frames: {err}")],
    };
    let _ = core.update(|cx| session::restore::reopen_frames(cx.editor()));
    restore_failures(core, &doc).await
}

async fn restore_session(core: &AsyncCx) -> Vec<String> {
    match core.read(|r| {
        let ed = r.editor();
        (
            ed.ext
                .get::<session::restore::StartupRestore>()
                .map(|outcome| outcome.0.clone()),
            record::previous(ed),
        )
    }) {
        Ok((Some(failures), _)) => failures,
        Ok((None, Some(doc))) => restore_failures(core, &doc).await,
        Ok((None, None)) => vec!["the saved session".to_owned()],
        Err(err) => vec![err.to_string()],
    }
}

async fn restore_failures(core: &AsyncCx, doc: &SessionDoc) -> Vec<String> {
    match session::restore::restore_at_start(core, doc).await {
        Ok(outcome) => outcome.failed,
        Err(err) => vec![err.to_string()],
    }
}

/// The terminal and agent exit hooks already cover their own processes.
fn stopping_jobs(core: &AsyncCx) -> Vec<(JobId, String)> {
    core.services()
        .jobs
        .list()
        .into_iter()
        .filter(|job| {
            job.query_on_exit
                && (matches!(job.owner, ned_proc::Owner::Buffer(_)) || job.owner == ned_git::cli::OWNER)
        })
        .map(|job| (job.id, job.label))
        .collect()
}

/// A shell at its prompt can be reopened. Check foreground programs only for restart.
async fn work_to_stop(core: &AsyncCx, restarting: bool) -> Result<(StopApproval, bool), CmdError> {
    let mut jobs = Vec::new();
    let mut turns = Vec::new();
    let mut uncertain = false;
    if restarting {
        let terminals = core.read(|r| {
            let ed = r.editor();
            ned_term::manager::buffers(ed)
                .iter()
                .copied()
                .filter(|b| ned_agents::hub::session_in(ed, *b).is_none())
                .collect::<Vec<_>>()
        })?;
        let commands = terminals
            .into_iter()
            .map(|b| ned_term::lifecycle::running_command(core, b));
        for command in future::join_all(commands).await {
            match command? {
                Some((job, RunningCommand::Program(name))) => jobs.push((job, name)),
                Some((job, RunningCommand::Possible(name))) => {
                    uncertain = true;
                    jobs.push((job, format!("Terminal {name}")));
                }
                None => {}
            }
        }
        turns = core.read(|r| ned_agents::hub::active_turns(r.editor()))?;
    }
    jobs.extend(stopping_jobs(core));
    let dir_ops = core.read(|r| ned_dir::ops::pending(r.editor()))?;
    let edits = core.read(|r| ned_core::edit_session::waiting(r.editor()))?;
    Ok((
        StopApproval {
            jobs,
            turns,
            dir_ops,
            edits,
        },
        uncertain,
    ))
}

fn stop_notice(work: &StopApproval, uncertain: bool) -> String {
    let names: Vec<_> = work
        .jobs
        .iter()
        .map(|(_, name)| name.as_str())
        .chain(work.turns.iter().map(|(_, _, name)| name.as_str()))
        .chain(work.dir_ops.iter().map(|(_, name)| name.as_str()))
        .collect();
    let mut notice = work
        .edits
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    if !notice.is_empty() && !names.is_empty() {
        notice.push(' ');
    }
    notice.push_str(&match names.as_slice() {
        [] => String::new(),
        [name] if uncertain => format!("{name} may be running a command."),
        _ if uncertain => format!("{} may still be running.", names.join(", ")),
        [name] => format!("{name} is running."),
        _ => format!("{} are running.", names.join(", ")),
    });
    notice
}

fn work_changed() -> CmdError {
    CmdError::failed(
        ned_base::ErrorKind::Conflict,
        &"The work that would stop has changed. Ask to restart again",
    )
}

async fn confirm_stop(
    core: &AsyncCx,
    asker: Option<Asker>,
    restarting: bool,
    mut accepted: StopApproval,
) -> Result<Option<StopApproval>, CmdError> {
    loop {
        let (work, uncertain) = work_to_stop(core, restarting).await?;
        if work.jobs.iter().all(|job| accepted.jobs.contains(job))
            && work.turns.iter().all(|turn| accepted.turns.contains(turn))
            && work.dir_ops.iter().all(|op| accepted.dir_ops.contains(op))
            && work.edits.iter().all(|edit| accepted.edits.contains(edit))
        {
            return Ok(Some(accepted));
        }
        let notice = stop_notice(&work, uncertain);
        let action = if restarting { "restart" } else { "exit" };
        let question = match work.jobs.len() + work.turns.len() + work.dir_ops.len() {
            0 if restarting => format!("{notice} Restart? "),
            0 => format!("{notice} Exit? "),
            1 => format!("{notice} Stop it and {action}? "),
            _ => format!("{notice} Stop them and {action}? "),
        };
        let spec = ArgSpec::YesNo {
            prompt: question.into(),
        };
        let asker = asker.clone().ok_or_else(work_changed)?;
        if prompt::ask(core, asker, &spec, None).await? != ArgValue::Bool(true) {
            return Ok(None);
        }
        accepted = work;
    }
}

pub(crate) async fn confirm_exit_jobs(
    core: &AsyncCx,
    inv: &Invocation,
) -> Result<Option<StopApproval>, CmdError> {
    confirm_stop(core, Some(Asker::of(inv)), false, StopApproval::default()).await
}

pub(crate) fn jobs_covered(core: &AsyncCx, ed: &ned_core::Editor, approved: &StopApproval) -> bool {
    stopping_jobs(core).iter().all(|job| approved.jobs.contains(job))
        && ned_core::edit_session::waiting(ed)
            .iter()
            .all(|edit| approved.edits.contains(edit))
        && ned_dir::ops::pending(ed)
            .iter()
            .all(|op| approved.dir_ops.contains(op))
}

fn restart(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let question = confirm_stop(&core, Some(Asker::of(&inv)), true, StopApproval::default());
        if let Some(approved) = prompt::exit_questions(question).await? {
            server::restart_command(&core, &inv, approved).await?;
        }
        Ok(())
    })
}

ned_core::declare_options! {
    /// Start ned's server at login. This runs `ned-editor --fg-daemon` through the systemd user unit
    /// `ned.service` on Linux, the `ned.server` LaunchAgent on macOS or the `ned` value of your
    /// `Run` registry key on Windows. Turning this off disables the login item.
    /// Set `ned.opt.server.autostart = true` in `init.lua` or `autostart = true` under `[server]` in `settings.toml`.
    pub AUTOSTART: bool = "server.autostart", default false, scopes GLOBAL, apply apply_autostart;
}

struct AutostartRequest {
    enable: bool,
    /// The entry this write must still own to roll it back.
    held: Option<(Value, Provenance)>,
    /// The entry before the change, or the last successful write if requests overlap.
    previous: Option<(Value, Provenance)>,
    /// Superseding a write must not cancel the command that requested it.
    cancel: CancelToken,
}

/// Write one login item at a time. Only the latest change needs to run next.
#[derive(Default)]
struct AutostartWrites {
    /// A new request can stop this one until its first change.
    running: Option<CancelToken>,
    next: Option<AutostartRequest>,
}

impl AutostartWrites {
    fn begin(ed: &mut ned_core::Editor, request: AutostartRequest) -> Option<AutostartRequest> {
        let writes = ed.ext.get_or_default::<Self>();
        if let Some(running) = &writes.running {
            running.cancel();
            writes.next = Some(request);
            return None;
        }
        writes.running = Some(request.cancel.clone());
        Some(request)
    }

    /// A queued request inherits the last successful setting. Only the last failure can roll back.
    fn end(
        cx: &mut Cx<'_>,
        done: AutostartRequest,
        written: Result<std::io::Result<()>, Cancelled>,
    ) -> Option<AutostartRequest> {
        let writes = cx.editor().ext.get_or_default::<Self>();
        if let Some(mut next) = writes.next.take() {
            writes.running = Some(next.cancel.clone());
            next.previous = if matches!(written, Ok(Ok(()))) {
                done.held
            } else {
                done.previous
            };
            return Some(next);
        }
        writes.running = None;
        let reason = match written {
            Ok(Ok(())) => return None,
            Err(Cancelled) => "cancelled".to_owned(),
            Ok(Err(err)) => err.to_string().replace(['\r', '\n'], " "),
        };
        let (what, was) = if done.enable {
            ("enable", "off")
        } else {
            ("disable", "on")
        };
        let mut text = format!("Cannot {what} ned's login item ({reason})");
        if let Some(option) = cx.editor().reg.options.id(AUTOSTART.name)
            && store::restore_if_held(cx, option, OptScope::Global, done.held.as_ref(), done.previous)
        {
            text.push_str(&format!(". `{}` is {was} again", AUTOSTART.name));
        }
        cx.editor().message_literal(text);
        None
    }
}

/// Apply the final startup setting once. An explicit false can undo an earlier run's login item.
pub(crate) fn reconcile_autostart(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(option) = ed.reg.options.id(AUTOSTART.name) else {
        return;
    };
    let held = store::held(ed, option, &OptScope::Global);
    let Some((Value::Bool(enable), _)) = &held else {
        return;
    };
    let request = AutostartRequest {
        enable: *enable,
        // The default is off. A failed removal need not erase an explicit false.
        previous: if *enable { None } else { held.clone() },
        held,
        cancel: CancelToken::detached(),
    };
    queue_autostart(cx, request);
}

fn apply_autostart(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let enable = args.first().and_then(Value::as_bool).unwrap_or(false);
    let cancel = cx
        .core()
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel.child());
    let ed = cx.editor();
    let option = ed.reg.options.id(AUTOSTART.name);
    let request = AutostartRequest {
        enable,
        held: option.and_then(|option| store::held(ed, option, &OptScope::Global)),
        previous: option.and_then(|option| store::previous(ed, option, &OptScope::Global)),
        cancel,
    };
    queue_autostart(cx, request);
    Ok(Value::Nil)
}

fn queue_autostart(cx: &mut Cx<'_>, request: AutostartRequest) {
    let ed = cx.editor();
    // Configuration tools load the same files but never enter the running phase.
    if ed.phase() != ned_display::CorePhase::Running {
        return;
    }
    let Some(dirs) = ed.ext.get::<Dirs>().cloned() else {
        return;
    };
    let Some(request) = AutostartWrites::begin(ed, request) else {
        return;
    };
    cx.spawn(TaskScope::Detached, "server.autostart", move |core| {
        Box::pin(async move {
            let mut next = Some(request);
            while let Some(request) = next {
                let written = write_login_item(&core, request.enable, &dirs, &request.cancel).await;
                next = core
                    .update(|cx| AutostartWrites::end(cx, request, written))
                    .ok()
                    .flatten();
            }
        })
    });
}

#[expect(clippy::disallowed_methods, reason = "finds the program on the I/O pool")]
async fn write_login_item(
    core: &AsyncCx,
    enable: bool,
    dirs: &Dirs,
    cancel: &CancelToken,
) -> Result<std::io::Result<()>, Cancelled> {
    let _interrupt = core.keep_interruptible(cancel);
    let cpu = &core.services().cpu;
    let program = if enable {
        match cpu
            .run(Prio::Io, cancel.clone(), |_| autostart::own_program())
            .await?
        {
            Ok(own) => Some(own),
            Err(err) => return Ok(Err(err)),
        }
    } else {
        None
    };
    cancel.check()?;
    let (dirs, stop) = (dirs.clone(), cancel.clone());
    cpu.run(Prio::Io, CancelToken::never(), move |_| {
        stop.check()?;
        Ok(autostart::set(program.as_deref(), &dirs))
    })
    .await?
}

struct CliContext {
    cli: Option<PathBuf>,
    home: PathBuf,
    path_var: Option<std::ffi::OsString>,
    cpu: ned_base::CpuPool,
}

async fn cli_context(core: &AsyncCx, cancel: &CancelToken) -> Result<CliContext, CmdError> {
    let services = core.services();
    let home = services
        .env
        .user_value("HOME".as_ref())
        .map(|home| home.map(PathBuf::from))
        .unwrap_or_else(platform_dirs::home)
        .filter(|home| home.is_absolute())
        .ok_or_else(|| CmdError::user("No home folder (HOME is not set)"))?;
    let path_var = services.env.user_path();
    let cpu = services.cpu.clone();
    #[expect(clippy::disallowed_methods, reason = "finds the client on the I/O pool")]
    let cli = on_io(&cpu, cancel, cli_link::own_cli).await?;
    Ok(CliContext {
        cli,
        home,
        path_var,
        cpu,
    })
}

impl CliContext {
    async fn folders(&self, cancel: &CancelToken) -> Result<Vec<PathBuf>, CmdError> {
        let (home, path, cli) = (self.home.clone(), self.path_var.clone(), self.cli.clone());
        on_io(&self.cpu, cancel, move || {
            cli_link::folders(&home, path.as_deref(), cli.as_deref())
        })
        .await
    }
}

/// For writes, pass a non-cancellable token and check the command token before the first
/// change so the caller always learns the outcome.
async fn on_io<T: Send + 'static>(
    cpu: &ned_base::CpuPool,
    cancel: &CancelToken,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CmdError> {
    let result = cpu.run(Prio::Io, cancel.clone(), move |_| f()).await?;
    cancel.check()?;
    Ok(result)
}

fn link_cli(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let _search = core.keep_interruptible(&inv.cancel);
        let found = cli_context(&core, &inv.cancel).await?;
        let cli = found
            .cli
            .as_ref()
            .ok_or_else(|| CmdError::user("No `ned` beside this ned-editor to link"))?;
        let offered = found.folders(&inv.cancel).await?;
        let CliContext {
            home, path_var, cpu, ..
        } = found;
        let choices: Arc<[Choice]> = offered
            .iter()
            .map(|folder| Choice::new(shown(folder).into_owned(), Vec::new()))
            .collect();
        let spec = ArgSpec::Choose {
            prompt: Arc::from("Link ned into folder: "),
            source: SourceSpec::Ordered(choices),
        };
        let default = shown(&offered[0]).into_owned();
        let answer = match ask_with_default(&core, Asker::of(&inv), &spec, &default).await? {
            ArgValue::Text(text) if !text.trim().is_empty() => {
                expand_tilde_in(text.trim().as_ref(), Some(&home), Style::HOST).into_owned()
            }
            _ => offered[0].clone(),
        };
        let folder = answer.clone();
        inv.cancel.check()?;
        let (target, cancel) = (cli.clone(), inv.cancel.clone());
        let make = move || cli_link::link(&target, &folder, &cancel);
        let linked = on_io(&cpu, &CancelToken::never(), make)
            .await?
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::Interrupted => CmdError::Cancelled,
                _ => CmdError::user(format!("No link made: {err}")),
            })?;
        let at = shown(&answer.join("ned")).into_owned();
        let on_path = cli_link::on_path(&answer, path_var.as_deref());
        let undo = link_undo(&at, on_path || answer == cli_link::default_folder(&home));
        let mut text = match linked {
            Linked::Made => format!("Linked {at} to {}; {undo}", shown(cli)),
            Linked::Replaced => format!(
                "Linked {at} to {}, replacing a link to a ned that is gone; {undo}",
                shown(cli)
            ),
            Linked::Already => format!("{at} links to this ned already"),
        };
        if !on_path {
            text.push_str(&format!(
                ". {0} is not on your PATH: add `export PATH=\"{0}:$PATH\"` to your shell's profile \
                 (~/.zprofile for zsh) and open a new terminal",
                shown(&answer)
            ));
        }
        core.update(|cx| cx.editor().message(text))?;
        Ok(())
    })
}

/// `server.unlink_cli` looks only in ~/.local/bin and PATH's folders.
fn link_undo(at: &str, can_unlink: bool) -> String {
    if can_unlink {
        format!(r"`\[server.unlink_cli]` or removing {at} undoes it")
    } else {
        format!("remove {at} to undo it")
    }
}

/// Leave links to other installations in place.
fn unlink_cli(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let _search = core.keep_interruptible(&inv.cancel);
        let found = cli_context(&core, &inv.cancel).await?;
        let text = remove_links(found, &inv.cancel).await?;
        core.update(|cx| cx.editor().message(text))?;
        Ok(())
    })
}

async fn remove_links(found: CliContext, cancel: &CancelToken) -> Result<String, CmdError> {
    let folders = found.folders(cancel).await?;
    let CliContext { cli, cpu, .. } = found;
    let mut cancel = cancel.clone();
    let remove = move || {
        let (mut removed, mut failed) = (Vec::new(), Vec::new());
        for folder in folders {
            cancel.check()?;
            match cli_link::unlink(cli.as_deref(), &folder, &cancel) {
                Ok(true) => {
                    if removed.is_empty() {
                        // Once a link is gone, finish the batch so cancellation cannot hide a partial removal.
                        cancel = CancelToken::never();
                    }
                    removed.push(folder.join("ned"));
                }
                Ok(false) => {}
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
                    return Err(CmdError::Cancelled);
                }
                Err(err) => failed.push(format!("{}: {err}", shown(&folder))),
            }
        }
        Ok((removed, failed))
    };
    let (removed, failed) = on_io(&cpu, &CancelToken::never(), remove).await??;
    let mut text = if removed.is_empty() {
        "No link to this ned in ~/.local/bin or the folders of your PATH".to_owned()
    } else {
        let names: Vec<String> = removed.iter().map(|at| shown(at).into_owned()).collect();
        format!("Removed {}", names.join(", "))
    };
    if !failed.is_empty() {
        text.push_str(&format!("; not checked: {}", failed.join("; ")));
    }
    Ok(text)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(
        CommandDef::anywhere(
            "server.exit",
            "Offer to save modified files, ask about leaving them and about running processes, then close the editor \
             with all its windows.",
            Handler::Async(runtime::ask_and_exit),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    reg.command(
        CommandDef::anywhere(
            "server.restart",
            "Restart ned and restore the current session, windows and unsaved file edits.\n\n\
             Save or close edited untitled documents and hex views first. With `-Q`, save all edits first.\n\
             If a session is still loading, ned waits for it to finish. The key in the notice cancels only this restart request.",
            Handler::Async(restart),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    reg.command(
        CommandDef::anywhere(
            "server.link_cli",
            "Link this editor's `ned` launcher into `~/.local/bin` or another directory you choose.\n\n\
             Choose a directory on your PATH. No admin rights are needed. An existing launcher \
             is never overwritten. Use `\\[server.unlink_cli]` to remove a link in `~/.local/bin` \
             or on your PATH. On Windows, run `ned --register` instead.",
            Handler::Async(link_cli),
        )
        .only_on("Linux and macOS", cli_link::NOT_NEEDED.is_none())
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    reg.command(
        CommandDef::anywhere(
            "server.unlink_cli",
            "Remove links to this `ned` in ~/.local/bin and your PATH's folders, from any buffer. \
             This also removes links to a missing `ned`, whoever created them. Links to other installed copies stay.",
            Handler::Async(unlink_cli),
        )
        .only_on("Linux and macOS", cli_link::NOT_NEEDED.is_none())
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "the test thread prepares files and waits for the editor"
    )]

    use super::*;
    use crate::headless::{Harness, HarnessOpts};
    use ned_api_proto::frame::{FrameNewParams, FrameNewResult, ServerExitResult};
    use ned_core::option::{SetRequest, Source, frame_opt};
    use ned_rpc::{Offload, RawJson, RpcError};

    fn set_autostart(h: &mut Harness, on: bool) {
        h.update(|cx| {
            let option = cx.editor().reg.options.id(AUTOSTART.name).expect("the option");
            let request = SetRequest {
                option,
                scope: OptScope::Global,
                value: Some(Value::Bool(on)),
                source: Source::Session,
            };
            store::set_now(cx, request).expect("a value of the option's type");
        });
        h.settle();
    }

    #[test]
    fn startup_writes_only_the_final_explicit_login_setting() {
        use ned_display::CorePhase;

        for (settings, init, expected) in [
            ("", "", None),
            ("false", "", Some("disable")),
            ("true", "", Some("enable")),
            ("true", "ned.opt.server.autostart = false", Some("disable")),
        ] {
            let mut h = Harness::new(HarnessOpts::default()).unwrap();
            let config = h.isolation().dirs().config().to_owned();
            if !settings.is_empty() {
                std::fs::write(
                    config.join("settings.toml"),
                    format!("[server]\nautostart = {settings}\n"),
                )
                .unwrap();
            }
            std::fs::write(config.join("init.lua"), init).unwrap();
            h.update(|cx| cx.editor().set_phase(CorePhase::Starting));
            h.run("configure", |core| async move {
                let reports = ned_lua::unit::run_startup(&core, &config).await;
                assert!(crate::check_config::passed(&reports));
            })
            .unwrap();
            h.update(|cx| {
                assert!(cx.editor().ext.get::<AutostartWrites>().is_none());
                cx.editor().set_phase(CorePhase::Running);
                reconcile_autostart(cx);
            });
            h.settle();
            // The test guard refuses each attempt, so its errors count the writes.
            let messages = h.buffer("Messages");
            assert_eq!(
                messages.matches("ned's login item").count(),
                usize::from(expected.is_some())
            );
            if let Some(action) = expected {
                assert!(
                    messages.contains(&format!("Cannot {action} ned's login item")),
                    "{messages}"
                );
            }
        }
    }

    #[test]
    fn a_failed_login_write_restores_an_explicit_default_and_its_source() {
        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        let (option, previous) = h.update(|cx| {
            let option = cx.editor().reg.options.id(AUTOSTART.name).expect("the option");
            let request = SetRequest {
                option,
                scope: OptScope::Global,
                value: Some(Value::Bool(false)),
                source: Source::SettingsToml { line: 2, col: 1 },
            };
            store::set_now(cx, request).unwrap();
            (option, store::held(cx.editor(), option, &OptScope::Global))
        });
        assert!(previous.is_some());
        set_autostart(&mut h, true);
        let restored = h.update(|cx| store::held(cx.editor(), option, &OptScope::Global));
        assert_eq!(restored, previous);
    }

    #[test]
    fn a_failed_login_item_removal_can_undo_a_settings_revert() {
        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        // Hold the queue so the test can complete each request without touching the OS.
        let change = |h: &mut Harness, enable: bool| {
            h.update(|cx| {
                cx.editor().ext.get_or_default::<AutostartWrites>().running = Some(CancelToken::detached());
            });
            h.keys(&format!(
                "M-x settings.change RET server.autostart RET {enable} RET"
            ))
            .settle();
            h.update(|cx| {
                let request = cx
                    .editor()
                    .ext
                    .get_or_default::<AutostartWrites>()
                    .next
                    .take()
                    .expect("queued");
                assert_eq!(request.enable, enable);
                request
            })
        };
        let on = change(&mut h, true);
        let enabled = on.held.clone();
        h.update(|cx| assert!(AutostartWrites::end(cx, on, Ok(Ok(()))).is_none()));
        let off = change(&mut h, false);
        h.update(|cx| {
            let option = cx.editor().reg.options.id(AUTOSTART.name).expect("the option");
            assert_eq!(store::held(cx.editor(), option, &OptScope::Global), off.held);
            let refused = Ok(Err(std::io::Error::other("refused")));
            assert!(AutostartWrites::end(cx, off, refused).is_none());
            assert_eq!(store::held(cx.editor(), option, &OptScope::Global), enabled);
            assert!(frame_opt(cx.editor(), AUTOSTART, ned_base::FrameId::default()));
        });
    }

    #[test]
    fn cancelling_a_login_item_lookup_ends_the_wait_for_the_program() {
        let mut h = Harness::new(HarnessOpts {
            cpu: Some(one_io_worker()),
            ..Default::default()
        })
        .expect("editor");
        h.run("test.autostart", |core| async move {
            let dirs = core
                .read(|r| r.editor().ext.get::<Dirs>().cloned())
                .unwrap()
                .unwrap();
            let (resume, worker) = hold_io(&core);
            let cancel = CancelToken::detached();
            let writing = write_login_item(&core, true, &dirs, &cancel);
            let mut writing = std::pin::pin!(writing);
            assert!(futures_util::poll!(writing.as_mut()).is_pending());
            cancel.cancel();
            let ended = tokio::time::timeout(std::time::Duration::from_secs(5), writing).await;
            drop(resume);
            worker.await.unwrap();
            assert!(matches!(ended, Ok(Err(Cancelled))), "{ended:?}");

            // Disabling needs only the write. Cancel after it is queued, before the worker starts it.
            let (resume, worker) = hold_io(&core);
            let cancel = CancelToken::detached();
            let writing = write_login_item(&core, false, &dirs, &cancel);
            let mut writing = std::pin::pin!(writing);
            assert!(futures_util::poll!(writing.as_mut()).is_pending());
            cancel.cancel();
            assert!(
                futures_util::poll!(writing.as_mut()).is_pending(),
                "no lookup to cancel"
            );
            drop(resume);
            worker.await.unwrap();
            assert!(matches!(writing.await, Err(Cancelled)));
        })
        .expect("the lookup ended");
    }

    fn autostart_request(cx: &mut Cx<'_>, enable: bool) -> AutostartRequest {
        let option = cx.editor().reg.options.id(AUTOSTART.name).expect("the option");
        // As the option's setter stores it, without starting a real write.
        let previous = store::held(cx.editor(), option, &OptScope::Global);
        let held = Some((Value::Bool(enable), Provenance::now(Source::Session)));
        store::restore_if_held(cx, option, OptScope::Global, previous.as_ref(), held.clone());
        AutostartRequest {
            enable,
            held,
            previous,
            cancel: CancelToken::detached(),
        }
    }

    #[test]
    fn a_failed_login_item_never_overwrites_a_newer_choice() {
        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        let refused = || Ok(Err(std::io::Error::other("refused")));
        h.update(|cx| {
            let on = autostart_request(cx, true);
            let on = AutostartWrites::begin(cx.editor(), on).expect("nothing is written yet");
            assert!(AutostartWrites::end(cx, on, Ok(Ok(()))).is_none());

            let off = autostart_request(cx, false);
            let off = AutostartWrites::begin(cx.editor(), off).expect("nothing is written yet");
            let stop = off.cancel.clone();
            let on = autostart_request(cx, true);
            assert!(AutostartWrites::begin(cx.editor(), on).is_none());
            let newer = autostart_request(cx, false);
            assert!(
                AutostartWrites::begin(cx.editor(), newer).is_none(),
                "one at a time"
            );
            assert!(stop.is_cancelled(), "the older write stops if it can");
            let newer = AutostartWrites::end(cx, off, refused()).expect("the newer one is next");
            assert!(!frame_opt(cx.editor(), AUTOSTART, ned_base::FrameId::default()));

            assert!(AutostartWrites::end(cx, newer, refused()).is_none());
            assert!(
                frame_opt(cx.editor(), AUTOSTART, ned_base::FrameId::default()),
                "the item is still there"
            );
        });
        let echo = h.settle().echo().unwrap_or_default();
        assert!(echo.ends_with(". `server.autostart` is on again"), "{echo}");
    }

    #[test]
    fn an_interrupted_search_for_links_removes_none() {
        use ned_platform::test_tools::{Scratch, unix_only};
        if !unix_only("ned makes no links on Windows") {
            return;
        }
        let dir = Scratch::new("unlink-interrupted").expect("scratch");
        let cli = dir.join("app/ned");
        std::fs::create_dir_all(dir.join("app")).expect("scratch");
        std::fs::write(&cli, "").expect("scratch");
        let bin = cli_link::default_folder(&dir.join("home"));
        cli_link::link(&cli, &bin, &CancelToken::never()).expect("a link");
        let stale = dir.join("stale");
        cli_link::link(&dir.join("old/ned"), &stale, &CancelToken::never()).expect("a stale link");
        let mut h = Harness::new(HarnessOpts {
            cpu: Some(one_io_worker()),
            ..Default::default()
        })
        .expect("editor");
        h.run("test.unlink", move |core| async move {
            let cpu = &core.services().cpu;
            let context = || CliContext {
                cli: Some(cli.clone()),
                home: dir.join("home"),
                path_var: Some(stale.as_os_str().to_owned()),
                cpu: cpu.clone(),
            };
            let links = [bin.join("ned"), stale.join("ned")];
            let (resume, worker) = hold_io(&core);
            let limit = std::time::Duration::from_secs(5);
            let cancel = CancelToken::detached();
            let mut removing = std::pin::pin!(remove_links(context(), &cancel));
            assert!(futures_util::poll!(removing.as_mut()).is_pending());
            cancel.cancel();
            let ended = tokio::time::timeout(limit, removing).await;
            drop(resume);
            worker.await.unwrap();
            assert!(matches!(ended, Ok(Err(CmdError::Cancelled))), "{ended:?}");
            cpu.run(Prio::Io, CancelToken::never(), |_| ()).await.unwrap();
            assert!(links.iter().all(|link| link.is_symlink()), "nothing was removed");
            let text = remove_links(context(), &CancelToken::detached()).await;
            assert!(text.expect("removed").starts_with("Removed "));
            assert!(links.iter().all(|link| !link.is_symlink()));
        })
        .expect("the command ended");
    }

    #[test]
    fn the_frames_of_a_session_not_written_ride_the_variables() {
        use std::collections::BTreeMap;

        use ned_core::session::doc::FrameRecord;

        let quake = FrameRecord {
            options: BTreeMap::from([("frame.class".to_owned(), serde_json::json!("com.local.quake"))]),
            ..FrameRecord::default()
        };
        let main = FrameRecord {
            space: Some("main".to_owned()),
            parked: true,
            ..FrameRecord::default()
        };
        let doc = SessionDoc {
            frames: vec![quake.clone(), main],
            ..SessionDoc::default()
        };
        let kept = Kept::frames_of(&doc);
        let [(session_var, session), (frames_var, frames)] = kept.vars();
        assert_eq!((session_var, session), (RESTARTED_SESSION_ENV, ""));
        assert_eq!(frames_var, RESTARTED_FRAMES_ENV);
        let carried = Kept::from_vars(session, frames.to_owned());
        assert_eq!(carried, kept);
        let Kept::Frames(json) = carried else {
            panic!("frames kept: {carried:?}");
        };
        let back: SessionDoc = serde_json::from_str(&json).expect("JSON");
        let parked = FrameRecord {
            parked: true,
            ..FrameRecord::default()
        };
        assert_eq!(back.frames, vec![quake.clone(), parked]);
        let mut noted = SessionDoc {
            frames: vec![quake],
            buffers: vec![session::doc::BufferEntry {
                kind: recipe::FILE.to_owned(),
                name: "notes".to_owned(),
                ..Default::default()
            }],
            ..SessionDoc::default()
        };
        assert_eq!(
            Kept::frames_of(&noted),
            Kept::Frames(serde_json::to_string(&noted).unwrap()),
            "its write failed: whole"
        );
        noted.buffers[0].name = "n".repeat(CARRIED_LIMIT);
        assert_eq!(
            Kept::frames_of(&noted),
            Kept::Frames(serde_json::to_string(&noted.frames_only()).unwrap()),
            "too long for a variable"
        );
        noted.frames[0].options.insert(
            "frame.class".into(),
            serde_json::Value::String("q".repeat(CARRIED_LIMIT)),
        );
        assert_eq!(
            Kept::frames_of(&noted),
            Kept::Nothing,
            "even the frames are too long"
        );
        assert_eq!(Kept::frames_of(&SessionDoc::default()), Kept::Nothing);
        assert_eq!(Kept::from_vars("1", String::new()), Kept::Session);
        assert_eq!(Kept::from_vars("", String::new()), Kept::Nothing);
    }

    #[test]
    fn a_restart_onto_a_clients_display_drops_the_servers_other_display() {
        let onto = |names: &[&str]| Restart {
            env: names.iter().map(|n| ((*n).to_owned(), "x".to_owned())).collect(),
            ..Restart::default()
        };
        assert_eq!(
            onto(&["DISPLAY", "XAUTHORITY"]).dropped(),
            ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
        );
        assert_eq!(
            onto(&["WAYLAND_DISPLAY"]).dropped(),
            ["WAYLAND_SOCKET", "DISPLAY"]
        );
        assert!(
            onto(&[]).dropped().is_empty(),
            "M-x server.restart keeps the server's display"
        );
    }

    #[test]
    fn a_slow_login_write_is_followed_by_the_last_setting() {
        let mut h = crate::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let begin = |cx: &mut Cx<'_>, enable| {
                let request = autostart_request(cx, enable);
                AutostartWrites::begin(cx.editor(), request)
            };
            let first = begin(cx, true).expect("nothing is written yet");
            for enable in [false, true, false] {
                assert!(begin(cx, enable).is_none());
            }
            let last = AutostartWrites::end(cx, first, Err(Cancelled)).expect("the last one");
            assert!(!last.enable && !last.cancel.is_cancelled());
            assert!(AutostartWrites::end(cx, last, Ok(Ok(()))).is_none());
            assert!(begin(cx, true).is_some());
        });
    }

    #[test]
    fn work_started_during_exit_confirmation_or_a_restore_needs_its_own_answer() {
        use ned_proc::{Capture, ChildContext, Collector, JobIo, JobSpec, KillPolicy, Session};

        for action in ["exit", "restart", "display"] {
            let mut h = Harness::new(HarnessOpts {
                services: crate::headless::ext::proc::services(),
                ..Default::default()
            })
            .unwrap();
            h.update(at_start);
            let restoring = (action != "exit").then(|| restore_begins(h.core()));
            if action == "display" {
                h.send(ned_display::UiMsg::Display(ned_display::DisplayEvent::Missing {
                    reason: "no display".into(),
                }));
                h.run("offer display restart", |core| async move {
                    assert_eq!(frame_request(&core, false).await.unwrap().status, "no_display");
                })
                .expect("offer restart");
            } else {
                h.keys(&format!("M-x server.{action} RET")).settle();
                if restoring.is_none() {
                    assert!(h.screen().contains("Really exit"), "{}", h.screen());
                }
            }
            // Stand in for a Git writer that acquires its turn while the command waits.
            let io = JobIo::Pipes {
                stdin: true,
                stdout: Capture::Discard,
                stderr: Capture::Discard,
            };
            let spec = JobSpec {
                program: ned_platform::test_tools::posix_sh(),
                args: vec!["-c".into(), "read line".into()],
                cwd: h.fixture().dir().to_owned(),
                context: ChildContext::Git,
                extra_env: vec![],
                io,
                input: None,
                label: "git push".into(),
                session: Session::Group,
                owner: ned_git::cli::OWNER,
                kill: KillPolicy::immediate(),
                cancel: CancelToken::detached(),
                query_on_exit: true,
            };
            let writer = h.core().services().jobs.spawn(spec, Collector::new(&io).sink());
            let _stop = writer.terminate_on_drop();
            if action == "display" {
                drop(restoring);
                h.run("answer display restart", |core| async move {
                    let err = frame_request(&core, true).await.expect_err("work changed");
                    assert!(err.message.contains("work"), "{err:?}");
                    assert!(!restarts(&core));
                    let fresh = frame_request(&core, false).await.unwrap();
                    assert!(fresh.reason.unwrap().contains("git push"));
                    assert_eq!(frame_request(&core, true).await.unwrap().status, "restarting");
                })
                .expect("show the new work");
                continue;
            }
            if let Some(restoring) = restoring {
                drop(restoring);
            } else {
                h.keys("y");
            }
            h.settle();
            assert!(
                h.screen()
                    .contains(&format!("git push is running. Stop it and {action}?")),
                "{}",
                h.screen()
            );
            h.keys("n").settle();
            assert!(!h.update(|cx| cx.editor().ending()));
            assert_eq!(stopping_jobs(h.core()).len(), 1);
        }
    }

    #[test]
    fn a_failed_recovery_write_leaves_the_file_open_and_editable() {
        let mut h = crate::headless::Harness::new(crate::headless::HarnessOpts {
            files: vec![("f".into(), "original".into())],
            ..Default::default()
        })
        .expect("editor");
        let root = h.update(|cx| {
            at_start(cx);
            recover::root(cx.editor()).unwrap()
        });
        std::fs::write(root, "not a directory").unwrap();
        h.keys("C-x C-f f RET x").settle();
        h.record_screens().keys("M-x server.restart RET").settle();
        assert!(h.buffer("Messages").contains("Cannot write the recovery copies"));
        h.keys("y").settle();
        assert_eq!(h.buffer("f"), "xyoriginal");
        let screens = h.screens();
        assert!(screens.iter().any(|s| s.contains("xoriginal")));
        assert!(screens.last().is_some_and(|s| s.contains("xyoriginal")));
        assert!(!restarts(h.core()));
    }

    async fn call(core: &AsyncCx, name: &str, request: RawJson) -> Result<RawJson, RpcError> {
        use ned_api::methods::{MethodCx, MethodTable};
        use ned_api::server::policy::{Caller, CallerClass};
        use ned_core::api_registry::ApiViews;

        let (methods, view) = core
            .read(|r| {
                let ed = r.editor();
                (MethodTable::of(ed), ed.ext.get::<ApiViews>().unwrap().latest())
            })
            .unwrap();
        let cx = MethodCx {
            caller: Caller {
                id: Default::default(),
                class: CallerClass::User,
                session: None,
                pid: None,
                profile: "user".into(),
            },
            view,
            core: core.services().core.clone(),
            cancel: CancelToken::detached(),
            offload: Offload::inline(),
        };
        methods.get(name).unwrap().call(cx, Some(request)).await
    }

    async fn frame_request(core: &AsyncCx, restart: bool) -> Result<FrameNewResult, RpcError> {
        let params = FrameNewParams {
            display: [("DISPLAY".into(), ":2".into())].into(),
            restart,
            ..FrameNewParams::default()
        };
        let reply = call(core, "frame.new", RawJson::encode(&params).unwrap()).await?;
        Ok(reply.decode().unwrap())
    }

    async fn exit_request(core: &AsyncCx) -> Result<ServerExitResult, RpcError> {
        let nothing = RawJson::encode(&serde_json::json!({})).unwrap();
        let reply = call(core, "server.exit", nothing).await?;
        Ok(reply.decode().unwrap())
    }

    fn one_io_worker() -> ned_base::PoolConfig {
        ned_base::PoolConfig {
            io_workers: 1,
            ..ned_base::PoolConfig::small()
        }
    }

    fn edited_file_with_one_io_worker() -> Harness {
        let mut h = Harness::new(HarnessOpts {
            files: vec![("f".into(), "original".into())],
            cpu: Some(one_io_worker()),
            ..Default::default()
        })
        .expect("editor");
        h.keys("C-x C-f f RET x").settle();
        h
    }

    #[test]
    fn logout_and_a_windowless_exit_refuse_unsaved_hex_bytes() {
        let mut h = edited_file_with_one_io_worker();
        h.update(at_start);
        h.keys("M-x hex.find_file RET f RET").settle();
        h.keys("4").settle();
        let (reply, wait) = std::sync::mpsc::sync_channel(1);
        h.send(ned_display::UiMsg::Logout(reply)).settle();
        assert_eq!(wait.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected));
        assert!(
            h.buffer("Messages")
                .contains("Logout cancelled: Save or close f (hex)")
        );
        h.send(ned_display::UiMsg::Display(ned_display::DisplayEvent::Missing {
            reason: "no display".into(),
        }));
        h.run("ned call server.exit", |core| async move {
            let err = exit_request(&core).await.expect_err("no recovery for hex bytes");
            assert!(err.message.contains("hex views"), "{err}");
        })
        .expect("exit answered");
        assert!(h.buffer("f (hex)").starts_with("00000000: 4f"));
    }

    fn signal_draft(h: &mut Harness, name: &str) -> String {
        h.update(at_start);
        let session = h
            .run("SIGTERM", |core| async move {
                core.update(|cx| assert!(server::end(cx, End::Unasked("SIGTERM"))))
                    .unwrap();
                runtime::exit_sequence(&core).await;
                recover::sessions(&core).await
            })
            .expect("the exit ended");
        assert_eq!(session.len(), 1, "{session:?}");
        let session = &session[0];
        assert_eq!(session.copies.len(), 1);
        let copy = &session.copies[0];
        assert_eq!(copy.buffer, name);
        assert_eq!(copy.file, None);
        std::fs::read_to_string(session.dir.join(&copy.name)).expect("the draft")
    }

    #[test]
    fn a_signal_keeps_the_bytes_of_an_edited_hex_view() {
        let mut h = Harness::new(HarnessOpts {
            files: vec![("bytes.bin".into(), "0abc".into())],
            ..Default::default()
        })
        .expect("editor");
        h.keys("M-x hex.find_file RET bytes.bin RET").settle();
        h.keys("f f").settle();
        let rows = signal_draft(&mut h, "bytes.bin (hex)");
        assert_eq!(ned_edit::hex::parse_rows(&rows).unwrap(), b"\xffabc");
        assert_eq!(h.fixture().read("bytes.bin").as_deref(), Some("0abc"));
    }

    #[test]
    fn a_signal_keeps_the_latest_edit_while_git_is_still_staging() {
        use crate::headless::{ext, lua};

        let h = Harness::new(HarnessOpts {
            services: ext::git::services(),
            ..Default::default()
        })
        .expect("editor");
        let setup = r#"
            local t = ned.test
            local s = dofile(t.root() .. "/tests/data/git/staging.lua")
            s.compare()
            t.git.lock(s.g.dir)
            s.insert("first")
            t.ok(t.git.busy(10000), "Git waits for the index")
            s.insert("latest")
            t.eq(t.buffer(s.copy), nil, "the comparison still holds the edit")
        "#;
        let mut h = lua::run_on(h, "staging.lua", setup, PathBuf::new()).expect("staging");
        let text = h.buffer("a.txt @ index");
        assert!(text.starts_with("latest\nfirst\n"), "{text}");
        assert_eq!(signal_draft(&mut h, "a.txt (not staged)"), text);
    }

    #[test]
    fn a_failed_copy_or_a_cancelled_logout_leaves_the_editor_running() {
        let mut h = edited_file_with_one_io_worker();
        let root = h.update(|cx| {
            at_start(cx);
            recover::root(cx.editor()).unwrap()
        });
        std::fs::write(&root, "not a directory").unwrap();
        let (reply, wait) = std::sync::mpsc::sync_channel(1);
        h.send(ned_display::UiMsg::Logout(reply)).settle();
        assert_eq!(wait.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected));
        h.keys("y").settle();
        std::fs::remove_file(root).unwrap();
        let (reply, wait) = std::sync::mpsc::sync_channel(0);
        drop(wait);
        h.send(ned_display::UiMsg::Logout(reply)).settle();
        h.keys("z").settle();
        assert_eq!(h.buffer("f"), "xyzoriginal");
    }

    fn hold_io(
        core: &AsyncCx,
    ) -> (
        std::sync::mpsc::Sender<()>,
        impl Future<Output = Result<(), ned_base::Cancelled>>,
    ) {
        let (resume, hold) = std::sync::mpsc::channel();
        let worker = core.services().cpu.run(Prio::Io, CancelToken::never(), move |_| {
            let _ = hold.recv();
        });
        (resume, worker)
    }

    fn pause_clock() -> impl FnOnce() {
        tokio::time::pause();
        // A blocking task keeps Tokio from advancing the paused clock while ned's I/O
        // worker writes the copies on a separate pool.
        let (done, wait) = std::sync::mpsc::channel::<()>();
        drop(tokio::task::spawn_blocking(move || {
            let _ = wait.recv();
        }));
        // Waiting here could make the harness report idle before the caller finishes.
        move || {
            tokio::time::resume();
            drop(done);
        }
    }

    fn server_without_display() -> Harness {
        let mut h = edited_file_with_one_io_worker();
        h.update(at_start);
        h.send(ned_display::UiMsg::Display(ned_display::DisplayEvent::Missing {
            reason: "no display".into(),
        }));
        h.run("ned -c", |core| async move {
            assert_eq!(frame_request(&core, false).await.unwrap().status, "no_display");
        })
        .expect("offer restart");
        h
    }

    #[test]
    fn a_failed_client_restart_returns_the_write_error_and_keeps_serving() {
        let mut h = server_without_display();
        let frame = h.update(|cx| {
            std::fs::write(recover::root(cx.editor()).unwrap(), "not a directory").unwrap();
            server::parked(cx.editor()).unwrap()
        });
        h.run("restart on the client's display", |core| async move {
            let err = frame_request(&core, true).await.expect_err("write failed");
            assert!(err.message.contains("Cannot write the recovery copies"), "{err}");
            assert_eq!(frame_request(&core, false).await.unwrap().status, "no_display");
        })
        .expect("the server still answers");
        assert_eq!(h.buffer("f"), "xoriginal");
        h.update(|cx| assert_eq!(server::parked(cx.editor()), Some(frame)));
        assert!(!restarts(h.core()));
    }

    #[test]
    fn a_client_restart_waits_for_the_recovery_copy() {
        use ned_platform::fs::rescue_format::{MANIFEST, parse_manifest};

        let mut h = server_without_display();
        h.run("restart on the client's display", |core| async move {
            let (resume, worker) = hold_io(&core);
            let resume_clock = pause_clock();
            let mut reply = std::pin::pin!(frame_request(&core, true));
            assert!(futures_util::poll!(reply.as_mut()).is_pending());
            assert_eq!(frame_request(&core, false).await.unwrap().status, "no_display");
            while core.services().cpu.in_flight() < 2 {
                core.idle().await;
            }
            assert!(futures_util::poll!(reply.as_mut()).is_pending());
            resume.send(()).unwrap();
            assert_eq!(reply.await.unwrap().status, "restarting");
            resume_clock();
            let restart = core
                .read(|r| r.editor().ext.get::<Ending>().unwrap().restart.clone().unwrap())
                .unwrap();
            assert_eq!(restart.env, [("DISPLAY".to_owned(), ":2".to_owned())]);
            let dir = restart.recovered.unwrap();
            let copies = parse_manifest(&std::fs::read_to_string(dir.join(MANIFEST)).unwrap());
            assert_eq!(copies.len(), 1);
            assert_eq!(
                std::fs::read_to_string(dir.join(&copies[0].name)).unwrap(),
                "xoriginal"
            );
            worker.await.unwrap();
        })
        .expect("restart answered");
    }

    fn ask_in(cx: &mut Cx<'_>) -> server::RestartReply {
        server::restart(cx, Vec::new(), None)
            .expect("not exiting")
            .expect("the editor can end")
    }

    fn ask(core: &AsyncCx) -> server::RestartReply {
        core.update(ask_in).expect("free")
    }

    fn restarts(core: &AsyncCx) -> bool {
        core.read(|r| {
            r.editor()
                .ext
                .get::<Ending>()
                .is_some_and(|e| e.restart.is_some())
        })
        .expect("free")
    }

    fn restore_begins(core: &AsyncCx) -> record::Paused {
        core.update(record::pause_now).expect("free")
    }

    /// Let the core process work queued by dropped guards.
    async fn settle(core: &AsyncCx) {
        core.services()
            .core
            .call("test", |_| {})
            .await
            .expect("the loop runs");
    }

    #[test]
    fn a_called_exit_with_no_window_to_ask_in_first_keeps_every_unsaved_text() {
        let mut h = server_without_display();
        let dir = h.path("");
        let root = h.update(|cx| {
            let draft = ned_core::files::context::untitled(cx.editor(), dir);
            cx.edit(draft).unwrap().replace(0..0, "draft").unwrap();
            let root = recover::root(cx.editor()).unwrap();
            std::fs::write(&root, "not a directory").unwrap();
            root
        });
        h.run("ned call server.exit", |core| async move {
            let err = exit_request(&core).await.expect_err("write failed");
            assert!(err.message.contains("Cannot write the recovery copies"), "{err}");
            assert_eq!(frame_request(&core, false).await.unwrap().status, "no_display");
            std::fs::remove_file(&root).unwrap();
            let resume_clock = pause_clock();
            assert_eq!(exit_request(&core).await.unwrap().status, "ending");
            resume_clock();
            core.update(|cx| {
                let ending = cx.editor().ext.get::<Ending>().unwrap();
                assert!(ending.recovered);
                assert!(!ending.asked && ending.restart.is_none());
            })
            .unwrap();
            let sessions = recover::sessions(&core).await;
            let names: Vec<_> = sessions[0].copies.iter().map(|c| c.buffer.as_str()).collect();
            assert_eq!(names, ["f", "Untitled"]);
        })
        .expect("exit answered");
    }

    fn clean_server_without_state() -> Harness {
        let mut h = server_without_display();
        h.update(|cx| {
            let file = cx.editor().buffers.by_name("f").unwrap();
            cx.edit(file).unwrap().replace(0..1, "").unwrap();
        });
        let saved = h.run("save", |core| async move {
            let file = core.read(|r| r.editor().buffers.by_name("f")).unwrap().unwrap();
            ned_core::files::save::save(&core, file, &CancelToken::never()).await
        });
        saved.expect("polled").expect("saved");
        h.update(|cx| {
            cx.editor().ext.insert(crate::runtime::StartupInfo {
                safe: false,
                bare: true,
            });
        });
        h
    }

    #[test]
    fn a_script_cannot_change_a_document_after_the_exit_was_decided() {
        let mut h = clean_server_without_state();
        h.run("ned call server.exit", |core| async move {
            let vm = ned_lua::Vm::of(&core).unwrap();
            vm.eval(
                &core,
                "init.lua",
                r#"
                told = {}
                function late()
                    local ok, err = pcall(function() ned.buffer.get("f"):insert("late ") end)
                    told[#told + 1] = tostring(ok) .. " " .. tostring(err)
                end
                ned.on("exit", late)
            "#,
            )
            .unwrap();
            assert_eq!(exit_request(&core).await.unwrap().status, "ending");
        })
        .expect("exit answered");
        let core = h.core();
        let vm = ned_lua::Vm::of(core).unwrap();
        vm.eval(core, "late", "late()").unwrap();
        let told = vm.eval(core, "told", "return table.concat(told, ', ')").unwrap();
        let told = told.as_str().expect("text");
        assert_eq!(told.matches("false").count(), 2, "{told}");
        assert_eq!(
            told.matches("The editor is ending. Cannot edit f").count(),
            2,
            "{told}"
        );
        assert_eq!(h.buffer("f"), "original");
    }

    #[test]
    fn a_called_exit_keeps_a_chosen_encoding_or_says_whose_it_cannot_keep() {
        let mut h = clean_server_without_state();
        let root = h.update(|cx| {
            cx.editor().ext.remove::<crate::runtime::StartupInfo>();
            recover::root(cx.editor()).unwrap()
        });
        h.run("ned call server.exit", |core| async move {
            let file = core.read(|r| r.editor().buffers.by_name("f")).unwrap().unwrap();
            let never = CancelToken::never();
            ned_core::files::encoding::set_encoding(&core, file, "UTF-16LE", &never)
                .await
                .expect("chosen");
            std::fs::write(&root, "not a directory").unwrap();
            exit_request(&core).await.expect_err("no copy keeps the choice");
            std::fs::remove_file(&root).unwrap();
            let resume_clock = pause_clock();
            assert_eq!(exit_request(&core).await.unwrap().status, "ending");
            resume_clock();
            let copy = recover::sessions(&core).await.remove(0).copies.remove(0);
            assert_eq!(
                (copy.encoding.as_str(), copy.was.as_deref()),
                ("UTF-16LE", Some("UTF-8"))
            );
        })
        .expect("exit answered");
    }

    fn bind(h: &mut Harness, key: &str, command: &str) {
        h.update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("test-keys");
            let mut reg = Registrar::new(ed, unit, ned_core::registry::OwnerClass::User);
            reg.bind("global", key, ned_core::keymap::Binding::command(command))
                .expect("bound");
        });
    }

    #[test]
    fn a_paste_still_waiting_for_the_clipboard_cannot_change_a_restarting_editor() {
        use ned_display::input_lane;

        let mut h = Harness::new(HarnessOpts {
            files: vec![("f".into(), "original".into())],
            ..Default::default()
        })
        .expect("editor");
        h.update(at_start);
        bind(&mut h, "<f8>", "edit.yank");
        bind(&mut h, "<f9>", "server.restart");
        h.keys("C-x C-f f RET").settle();
        // The loop does not hear of the exit, so the test sees how the paste ends.
        let (elsewhere, _input) = input_lane();
        h.update(|cx| cx.editor().ext.insert(runtime::ExitRequest::new(&elsewhere)));
        let reply = crate::headless::ext::clip::pending_read(&mut h, "<f9> <f8>");
        assert!(restarts(h.core()), "the paste holds nothing up");
        reply
            .expect("the paste asked")
            .send(Ok("pasted".to_owned()))
            .expect("it still waits");
        h.settle();
        assert_eq!(h.buffer("f"), "original");
        h.update(|cx| {
            assert!(
                cx.editor()
                    .messages
                    .lines()
                    .any(|line| line.contains("The editor is ending. Cannot edit f"))
            );
        });
        assert!(restarts(h.core()));
    }

    #[test]
    fn an_editor_without_state_does_not_restart_over_unsaved_changes() {
        let mut h = Harness::new(HarnessOpts {
            files: vec![("f".into(), "original".into())],
            ..Default::default()
        })
        .expect("editor");
        h.keys("C-x C-f f RET x").settle();
        h.update(|cx| {
            at_start(cx);
            cx.editor().ext.insert(crate::runtime::StartupInfo {
                safe: false,
                bare: true,
            });
        });
        h.keys("M-x server.restart RET").settle();
        assert!(h.buffer("Messages").contains("-Q keeps no recovery copies"));
        assert_eq!(h.buffer("f"), "xoriginal");
        assert!(!restarts(h.core()));
    }

    #[test]
    fn slow_recovery_respects_quit_timeout_and_concurrent_edits() {
        enum DuringWrite {
            Quit,
            Timeout,
            Edit,
            Draft(PathBuf),
        }
        let mut h = edited_file_with_one_io_worker();
        h.update(at_start);
        h.record_screens();
        for action in [
            DuringWrite::Quit,
            DuringWrite::Timeout,
            DuringWrite::Edit,
            DuringWrite::Draft(h.path("")),
        ] {
            h.run("slow recovery", move |core| async move {
                let (resume, worker) = hold_io(&core);
                let resume_clock = pause_clock();
                let restart = ask(&core);
                core.idle().await;
                match action {
                    DuringWrite::Quit => {
                        core.services().interrupt.quit.bump();
                        assert!(matches!(restart.await, Ok(Err(CmdError::Cancelled))));
                    }
                    DuringWrite::Timeout => {
                        tokio::time::advance(runtime::EXIT_DEADLINE * 2).await;
                        let err = restart.await.unwrap().expect_err("timed out");
                        assert!(err.to_string().contains("Recovery copies took longer"), "{err}");
                    }
                    DuringWrite::Edit => {
                        core.update(|cx| {
                            let file = cx.editor().buffers.by_name("f").unwrap();
                            cx.edit(file).unwrap().replace(0..1, "z").unwrap();
                        })
                        .unwrap();
                        resume.send(()).unwrap();
                        let err = restart.await.unwrap().expect_err("the copy is out of date");
                        assert!(err.to_string().contains("Buffers changed"), "{err}");
                    }
                    DuringWrite::Draft(dir) => {
                        while core.services().cpu.in_flight() < 2 {
                            core.idle().await;
                        }
                        core.update(|cx| {
                            let draft = ned_core::files::context::untitled(cx.editor(), dir);
                            cx.edit(draft).unwrap().insert(0, "draft").unwrap();
                        })
                        .unwrap();
                        resume.send(()).unwrap();
                        restart.await.unwrap().expect_err("the draft has no copy");
                    }
                }
                assert!(!core.read(|r| server::restart_underway(r.editor())).unwrap());
                resume_clock();
                drop(resume);
                worker.await.expect("unblocked");
            })
            .expect("recovery ended");
            h.keys("y").settle();
        }
        assert_eq!(h.buffer("f"), "zyyyyoriginal");
        assert_eq!(h.buffer("Untitled"), "draft");
        assert!(!restarts(h.core()));
        assert!(h.screens().iter().any(|s| s.contains("Saving recovery copies")));
    }

    fn text_of(core: &AsyncCx, b: BufferId) -> String {
        core.read(|r| {
            let text = r.editor().buffers.get(b).expect("the buffer").text();
            text.slice(0..text.len()).to_string()
        })
        .expect("free")
    }

    #[test]
    fn a_committed_exit_takes_no_more_edits() {
        let mut h = edited_file_with_one_io_worker();
        h.update(at_start);
        h.run("exit", |core| async move {
            let file = core
                .read(|r| r.editor().buffers.by_name("f").expect("open"))
                .unwrap();
            let insert_in = |b: BufferId| {
                move |cx: &mut Cx<'_>| {
                    cx.edit(b)
                        .and_then(|mut tx| tx.replace(0..0, "late "))
                        .map_err(|err| err.to_string())
                }
            };
            let insert = insert_in(file);
            let scratch = core
                .read(|r| r.editor().buffers.by_name("scratch").expect("scratch"))
                .unwrap();
            core.update(runtime::leave)
                .unwrap()
                .expect("the exit is asked for");
            // The loop finds the call in the turn that takes the quit.
            let client = core.services().core.call("api", insert);
            // Startup can still finish after exit was committed. It must not re-enable edits.
            core.update(|cx| cx.editor().set_phase(ned_display::CorePhase::Running))
                .unwrap();
            for (b, name) in [(file, "f"), (scratch, "scratch")] {
                let refused = core.update(insert_in(b)).unwrap().expect_err("nobody keeps it");
                let why = format!("Cannot edit {name}");
                assert!(
                    refused.contains(&why),
                    "a task that still runs hears why: {refused}"
                );
            }
            assert!(
                !matches!(client.await, Ok(Ok(()))),
                "a client never hears that a lost edit was made"
            );
            assert_eq!(text_of(&core, file), "xoriginal");
        })
        .expect("answered");
    }

    fn kept_with_unsaved_text(h: &mut Harness) -> Restarted {
        h.keys("C-x C-f f RET X").settle();
        h.keys("C-x 2").settle();
        let restarted = h
            .run("record", |core| async move {
                let doc = core
                    .update(|cx| {
                        let ed = cx.editor();
                        let frame = ed.focused_frame().unwrap();
                        let windows = ed.frames[frame].tab().unwrap().windows();
                        ed.views[windows[1]].sels.set(0, ned_text::Selection::at(9));
                        let lookup = (ed.views[windows[0]].buffer, 4, Some(windows[0]));
                        ned_core::view::jumps::set_places(ed, windows[0], &[lookup], &[]);
                        record::capture(ed)
                    })
                    .map(|capture| record::finish(&core, capture));
                let doc = doc.unwrap();
                let copies =
                    recover::write_now(&core, std::time::Duration::from_secs(60), &CancelToken::never())
                        .await
                        .unwrap();
                core.update(|cx| {
                    let ed = cx.editor();
                    let b = ed.buffers.by_name("f").unwrap();
                    ed.kill_buffer(b);
                })
                .unwrap();
                Restarted {
                    copies,
                    guest: None,
                    kept: Kept::Frames(serde_json::to_string(&doc).unwrap()),
                }
            })
            .expect("recorded");
        h.settle();
        assert!(restarted.copies.is_some());
        restarted
    }

    fn heads_of_f(core: &AsyncCx) -> Vec<usize> {
        core.read(|r| {
            let ed = r.editor();
            let b = ed.buffers.by_name("f").expect("open");
            let frame = ed.focused_frame().unwrap();
            let windows = ed.frames[frame].tab().unwrap().windows();
            assert!(windows.iter().all(|v| ed.views[*v].buffer == b));
            windows.iter().map(|v| ed.views[*v].sels.primary().head).collect()
        })
        .unwrap()
    }

    fn two_lines() -> Harness {
        Harness::new(HarnessOpts {
            files: vec![("f".into(), "abcdef\nghijkl\n".into())],
            ..Default::default()
        })
        .expect("editor")
    }

    /// Window and jump positions already refer to the unsaved text. Recovery must not shift them again.
    #[test]
    fn a_restart_puts_each_window_back_where_it_was_in_the_unsaved_text() {
        let mut h = two_lines();
        let restarted = kept_with_unsaved_text(&mut h);
        h.run("restart", |core| async move {
            restore_restarted(&core, &restarted, None).await;
            let file = core.read(|r| r.editor().buffers.by_name("f").unwrap()).unwrap();
            assert_eq!(text_of(&core, file), "Xabcdef\nghijkl\n");
            assert_eq!(heads_of_f(&core), [1, 9]);
            core.update(|cx| {
                let ed = cx.editor();
                let frame = ed.focused_frame().unwrap();
                let first = ed.frames[frame].tab().unwrap().windows()[0];
                ned_core::view::jumps::step(ed, first, false).expect("the recorded place");
            })
            .unwrap();
            assert_eq!(heads_of_f(&core), [4, 9]);
        })
        .expect("restored");
        h.settle();
    }

    #[test]
    fn a_restart_takes_only_its_own_copy_of_a_missing_file() {
        let mut h = two_lines();
        let restarted = kept_with_unsaved_text(&mut h);
        let file = h.path("f");
        std::fs::remove_file(&file).unwrap();
        let root = restarted.copies.as_deref().unwrap().parent().unwrap();
        let other = recover::Pending {
            name: "f".into(),
            file: Some(file),
            text: ned_text::Text::from("other server"),
            encoding: "UTF-8",
            bom: false,
            eol: ned_text::Eol::Lf,
            was: None,
            disk: recover::Disk::Missing,
        };
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        let other = recover::write_session(root, &[other], later).unwrap();
        h.run("restart", |core| async move {
            restore_restarted(&core, &restarted, None).await;
            let file = core.read(|r| r.editor().buffers.by_name("f").unwrap()).unwrap();
            assert_eq!(text_of(&core, file), "Xabcdef\nghijkl\n");
            assert_eq!(heads_of_f(&core), [1, 9]);
            let left = recover::sessions(&core).await;
            assert_eq!(left.len(), 1);
            assert_eq!(left[0].dir, other);
        })
        .expect("restored");
    }

    #[test]
    fn navigation_before_the_unsaved_text_is_back_is_kept() {
        let mut h = two_lines();
        let restarted = kept_with_unsaved_text(&mut h);
        h.run("restart", |core| async move {
            let _unsaved = session::restore::expect_unsaved_text(&core);
            let Kept::Frames(json) = &restarted.kept else {
                unreachable!()
            };
            assert!(restore_frames(&core, json).await.is_empty());
            core.update(|cx| {
                let ed = cx.editor();
                let frame = ed.focused_frame().unwrap();
                let windows = ed.frames[frame].tab().unwrap().windows();
                ed.views[windows[0]].sels.set(0, ned_text::Selection::at(3));
                // Returning to the original offset in the disk text is also a move.
                ed.views[windows[1]].sels.set(0, ned_text::Selection::at(0));
                ed.views[windows[1]].sels.set(0, ned_text::Selection::at(9));
            })
            .unwrap();
            let copies = restarted.copies.as_deref().unwrap();
            assert_eq!(recover::restore_all(&core, copies).await, 1);
            assert_eq!(
                heads_of_f(&core),
                [4, 10],
                "both keep the character they moved to"
            );
        })
        .expect("restored");
        h.settle();
    }

    /// The recorder has not started. The returned path is the session write lock.
    fn server_with_notes() -> (Harness, PathBuf) {
        let mut h = Harness::new(HarnessOpts {
            files: vec![("f".into(), "original".into())],
            cpu: Some(one_io_worker()),
            services: crate::assemble::ServiceOverrides {
                store: Some(Arc::new(|cx| {
                    ned_store::StoreService::open(ned_store::StoreConfig {
                        dir: cx.dirs.state().to_path_buf(),
                        cpu: cx.cpu.clone(),
                        clock: Arc::clone(cx.clock),
                        rt: cx.rt.clone(),
                    })
                })),
                ..Default::default()
            },
            ..Default::default()
        })
        .expect("editor");
        h.keys("C-x C-f f RET").settle();
        let lock = h.update(|cx| {
            at_start(cx);
            let ed = cx.editor();
            let scratch = ed.buffers.by_name("scratch").expect("scratch");
            cx.edit(scratch).unwrap().replace(0..0, "notes").unwrap();
            let dirs = cx.editor().ext.get::<Dirs>().unwrap();
            dirs.state().join("session").join("session.json.lock")
        });
        h.run("options", |core| async move {
            ned_lua::Vm::of(&core)
                .unwrap()
                .eval(&core, "init.lua", "ned.opt.session.save_scratch = true")
                .unwrap();
        })
        .expect("set");
        (h, lock)
    }

    fn server_with_kept_notes() -> (Harness, PathBuf) {
        let (mut h, lock) = server_with_notes();
        h.run("record", |core| async move {
            record::start(&core).await;
            assert!(record::save_now(&core, None).await.unwrap());
        })
        .expect("recording");
        (h, lock)
    }

    async fn restart_now(core: &AsyncCx) -> CmdResult {
        let check = core.update(|cx| RestartCheck::capture(cx.editor(), None))?;
        assert!(
            check.before.iter().all(|doc| doc.scratch) && check.scratch.len() == 1,
            "only the notes"
        );
        ask(core).await.expect("restart answered").map(drop)
    }

    fn restart_kept(core: &AsyncCx) -> Option<Kept> {
        core.read(|r| Some(r.editor().ext.get::<Ending>()?.restart.as_ref()?.kept.clone()))
            .unwrap()
    }

    fn break_session_writes(lock: &std::path::Path) {
        // Windows can keep a deleted name occupied until the last handle closes.
        // The recorder can create the file again between the two steps.
        for _ in 0..100 {
            std::fs::rename(lock, lock.with_extension("old")).unwrap();
            match std::fs::create_dir(lock) {
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                made => return made.unwrap(),
            }
        }
        panic!("the session lock is taken again and again");
    }

    #[test]
    fn a_restart_that_cannot_keep_the_scratch_text_leaves_the_editor_open() {
        let (mut h, lock) = server_with_kept_notes();
        let (full, secured, at_exit) = h
            .run("restart", |core| async move {
                let resume_clock = pause_clock();
                break_session_writes(&lock);
                let full = (restart_now(&core).await, restart_kept(&core));
                std::fs::rename(&lock, lock.with_extension("blocked")).unwrap();
                std::fs::rename(lock.with_extension("old"), &lock).unwrap();
                let secured = (restart_now(&core).await, restart_kept(&core));
                let mut restart = core
                    .read(|r| r.editor().ext.get::<Ending>().unwrap().restart.clone().unwrap())
                    .unwrap();
                let mut guards = Vec::new();
                assert!(restart.session_handoff(&mut guards).is_none());
                assert_eq!(
                    guards.len(),
                    1,
                    "hold off guest checkpoints until the replacement reads"
                );
                break_session_writes(&lock);
                let at_exit = runtime::session_for_restart(&core, Kept::Session).await;
                resume_clock();
                (full, secured, at_exit)
            })
            .expect("answered");
        let err = full.0.expect_err("the notes are nowhere");
        assert!(err.to_string().contains("Session save failed"), "{err}");
        assert_eq!(full.1, None, "the editor stays open");
        secured.0.expect("the session keeps the notes");
        assert_eq!(secured.1, Some(Kept::Session));
        assert_eq!(at_exit, Kept::Session, "the session written before the exit");
        assert!(h.buffer("scratch").starts_with("notes"));
    }

    #[test]
    fn a_restart_needs_the_scratch_text_in_the_saved_session() {
        use ned_core::registry::OwnerClass;

        for saved in [None, Some("older")] {
            let (mut h, _) = server_with_kept_notes();
            h.update(|cx| {
                let ed = cx.editor();
                let mut recipe = recipe::by_kind(ed, recipe::SCRATCH).unwrap();
                recipe.save = recipe::Saver::Rust(Rc::new(move |_, _| {
                    saved.map(|text| serde_json::json!({ "text": text }))
                }));
                let unit = ed.units.open("incomplete-scratch");
                recipe::define(&mut Registrar::new(ed, unit, OwnerClass::User), recipe);
            });
            h.run("restart", |core| async move {
                let resume_clock = pause_clock();
                let err = restart_now(&core).await.expect_err("the notes would be lost");
                resume_clock();
                assert!(err.to_string().contains("scratch text"), "{err}");
                assert_eq!(restart_kept(&core), None);
            })
            .expect("answered");
            assert_eq!(h.buffer("scratch"), "notes");
        }
    }

    #[test]
    fn a_restart_recovers_edits_to_scratch_after_save_as_in_the_visited_file() {
        let mut h = Harness::new(Default::default()).unwrap();
        h.update(at_start);
        h.keys("a C-x C-w").type_text("notes.txt").keys("RET").settle();
        let file = h.path("notes.txt");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\n");
        h.keys("b").settle();
        let saved = h.core().read(|r| record::capture(r.editor())).unwrap();
        let saved = record::finish(h.core(), saved);
        assert_eq!(saved.entry("notes.txt").unwrap().kind, recipe::FILE);
        let restarted = h
            .run("restart", |core| async move {
                let resume_clock = pause_clock();
                ask(&core).await.unwrap().unwrap();
                resume_clock();
                let copies = core
                    .read(|r| {
                        r.editor()
                            .ext
                            .get::<Ending>()?
                            .restart
                            .as_ref()?
                            .recovered
                            .clone()
                    })
                    .unwrap();
                assert!(copies.is_some(), "a file recovery copy");
                Restarted {
                    copies,
                    kept: Kept::Frames(serde_json::to_string(&saved).unwrap()),
                    guest: None,
                }
            })
            .unwrap();
        let dirs = h.isolation().dirs().clone();
        let mut next = Harness::new(Default::default()).unwrap();
        next.update(|cx| cx.editor().ext.insert(dirs));
        next.run("restore", move |core| async move {
            restore_restarted(&core, &restarted, None).await;
            core.read(|r| {
                let ed = r.editor();
                let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
                let b = ed.buffers.get(ed.views[view].buffer).unwrap();
                assert_eq!(b.file.as_ref().unwrap().path, file);
                assert!(b.unsaved_file());
            })
            .unwrap();
        })
        .unwrap();
        assert_eq!(next.buffer("notes.txt"), "ab\n");
    }

    #[test]
    fn restart_leaves_plugin_state_to_its_recipe_and_only_protects_user_edits_on_restore() {
        const PANEL: &str = r#"
            ned.opt.session.save_scratch = false
            ned.mode.define_major("notes-panel", { parent = "page" })
            function ned.commands_panel(title, items)
                local b = ned.buffer.create { name = title }
                b:insert(0, ("%d notes\n"):format(items))
                b:set_mode("notes-panel")
                return b
            end
            ned.session.recipe("notes-panel", {
                save = function(b) return { title = b.name, items = 3 } end,
                restore = function(data) return ned.commands_panel(data.title, data.items) end,
            })
        "#;
        let (mut h, _) = server_with_kept_notes();
        h.update(|cx| {
            let ed = cx.editor();
            ed.kill_buffer(ed.buffers.by_name("f").unwrap());
        });
        let saved = h
            .run("restart", |core| async move {
                let vm = ned_lua::Vm::of(&core).unwrap();
                vm.eval(&core, "init.lua", PANEL).unwrap();
                vm.eval(
                    &core,
                    "buffers.lua",
                    r#"
                        ned.commands_panel("panel", 3)
                        ned.buffer.create { name = "output" }:insert(0, "generated")
                    "#,
                )
                .unwrap();
                let resume_clock = pause_clock();
                ask(&core).await.unwrap().expect("both recipes saved");
                resume_clock();
                core.services()
                    .store
                    .document::<SessionDoc>(session::doc::DOC)
                    .get()
            })
            .expect("answered");
        drop(h);
        assert_eq!(saved.entry("panel").unwrap().kind, "notes-panel");
        assert_eq!(saved.entry("panel").unwrap().data["items"], 3);
        let mut next = Harness::new(Default::default()).unwrap();
        next.run("restore", move |core| async move {
            ned_lua::Vm::of(&core)
                .unwrap()
                .eval(&core, "init.lua", PANEL)
                .unwrap();
            session::restore::restore(&core, &saved).await.unwrap();
            let id = core
                .read(|r| r.editor().buffers.by_name("panel").unwrap())
                .unwrap();
            session::restore::materialize(&core, id).await.unwrap();
        })
        .expect("restored");
        assert_eq!(next.buffer("panel"), "3 notes\n");
        assert_eq!(next.buffer("output"), "generated");
        assert_eq!(next.buffer("scratch"), "notes");
        next.update(|cx| {
            let ed = cx.editor();
            let unsaved = keep_all_unsaved(ed);
            assert_eq!(unsaved.len(), 1);
            let id = ed.buffers.by_name("scratch").unwrap();
            assert!(ed.buffers.get(id).unwrap().unsaved_scratch());
        });
        next.keys("C-x k").type_text("output").keys("RET").settle();
        assert!(next.update(|cx| cx.editor().buffers.by_name("output").is_none()));
    }

    #[test]
    fn a_restart_keeps_notes_even_with_only_scratch_and_recording_its_text_off() {
        let (mut h, _) = server_with_kept_notes();
        h.update(|cx| {
            let ed = cx.editor();
            let file = ed.buffers.by_name("f").unwrap();
            ed.kill_buffer(file);
            assert_eq!(recover::capture(ed).len(), 1);
        });
        let saved = h
            .run("scratch only", |core| async move {
                ned_lua::Vm::of(&core)
                    .unwrap()
                    .eval(&core, "init.lua", "ned.opt.session.save_scratch = false")
                    .unwrap();
                let resume_clock = pause_clock();
                restart_now(&core).await.expect("notes secured");
                resume_clock();
                assert_eq!(restart_kept(&core), Some(Kept::Session));
                core.services()
                    .store
                    .document::<SessionDoc>(session::doc::DOC)
                    .get()
            })
            .expect("answered");
        drop(h);
        let mut next = Harness::new(Default::default()).unwrap();
        next.run("restart", move |core| async move {
            session::restore::restore(&core, &saved).await.unwrap();
        })
        .expect("restored");
        assert_eq!(next.buffer("scratch"), "notes");
        assert_eq!(next.update(|cx| recover::capture(cx.editor()).len()), 1);
    }

    #[test]
    fn notes_typed_while_the_session_is_written_keep_the_editor_open() {
        let (mut h, _) = server_with_kept_notes();
        let (done, kept) = h
            .run("restart", |core| async move {
                let resume_clock = pause_clock();
                let (resume, worker) = hold_io(&core);
                let mut restart = std::pin::pin!(restart_now(&core));
                assert!(futures_util::poll!(restart.as_mut()).is_pending());
                while core.services().cpu.in_flight() < 2 {
                    assert!(
                        futures_util::poll!(restart.as_mut()).is_pending(),
                        "waiting for the write"
                    );
                    core.idle().await;
                }
                core.update(|cx| {
                    let scratch = cx.editor().buffers.by_name("scratch").unwrap();
                    cx.edit(scratch).unwrap().replace(0..0, "more ").unwrap();
                })
                .unwrap();
                resume.send(()).unwrap();
                worker.await.unwrap();
                let done = restart.await;
                resume_clock();
                (done, restart_kept(&core))
            })
            .expect("answered");
        let err = done.expect_err("the written session lacks them");
        assert!(err.to_string().contains("Buffers changed"), "{err}");
        assert_eq!(kept, None);
        assert!(h.buffer("scratch").starts_with("more notes"));
    }

    #[test]
    fn a_session_that_cannot_be_written_comes_back_after_a_restart() {
        let (mut h, lock) = server_with_kept_notes();
        h.run("restart", |core| async move {
            break_session_writes(&lock);
            let kept = runtime::session_for_restart(&core, Kept::Nothing).await;
            assert!(matches!(kept, Kept::Frames(_)), "{kept:?}");
            core.update(|cx| {
                let ed = cx.editor();
                let file = ed.buffers.by_name("f").unwrap();
                ed.kill_buffer(file);
            })
            .unwrap();
            let [(_, session), (_, frames)] = kept.vars();
            let restarted = Restarted {
                copies: None,
                guest: None,
                kept: Kept::from_vars(session, frames.to_owned()),
            };
            restore_restarted(&core, &restarted, None).await;
            assert_eq!(heads_of_f(&core), [0], "in its window");
        })
        .expect("restored");
        assert_eq!(h.buffer("f"), "original");
    }

    #[test]
    fn a_guest_restarts_from_its_final_snapshot_and_keeps_recording_there() {
        let root = ned_platform::test_tools::Scratch::new("guest-restart").unwrap();
        let dirs = Dirs::under(&root, "ned-test-guest").unwrap();
        let first = root.join("first.txt");
        std::fs::write(&first, "first").unwrap();
        let path = root.join("guest.txt");
        std::fs::write(&path, "guest text").unwrap();
        let mut h = Harness::new(Default::default()).unwrap();
        let view = h.update(|cx| {
            let ed = cx.editor();
            ed.ext.insert(dirs.clone());
            ed.focused_view(ed.focused_frame().unwrap()).unwrap()
        });
        let mut restart = h
            .run("save guest", move |core| async move {
                let shared = core.services().store.document::<SessionDoc>(session::doc::DOC);
                shared.update(|doc| doc.pid = ned_platform::test_tools::ALWAYS_RUNNING_PID);
                record::start(&core).await;
                assert!(!record::save_now(&core, None).await.unwrap());
                assert!(record::snapshots(&core).await.unwrap().is_empty());
                ned_core::files::visit::find(&core, view, &first, &CancelToken::never())
                    .await
                    .unwrap();
                assert!(record::save_now(&core, None).await.unwrap());
                let guest = core.read(|r| record::guest(r.editor())).unwrap().unwrap();
                assert!(!guest.saved_at_exit());
                ned_core::files::visit::find(&core, view, &path, &CancelToken::never())
                    .await
                    .unwrap();
                core.update(server::decide_end).unwrap();
                let resume = pause_clock();
                let kept = runtime::session_for_restart(&core, Kept::Nothing).await;
                resume();
                assert_eq!(kept, Kept::Session);
                assert!(shared.get().is_empty());
                // A timeout during pruning can leave only frame settings in the environment.
                Restart {
                    guest: Some(guest),
                    kept: Kept::Frames("{}".into()),
                    ..Default::default()
                }
            })
            .expect("recorded");
        drop(h);
        let mut owners = Vec::new();
        let stamp = restart.session_handoff(&mut owners).unwrap();
        assert_ne!(stamp, 0);
        assert_eq!(restart.kept, Kept::Session);
        assert_eq!(owners.len(), 1);
        drop(owners);

        let reopen = |kept| {
            let mut next = Harness::new(Default::default()).unwrap();
            next.update(|cx| {
                let ed = cx.editor();
                ed.ext.insert(dirs.clone());
                ed.ext.insert(record::ResumedGuest(stamp));
                session::restore::reopen_frames(ed);
            });
            next.run("restore guest", move |core| async move {
                let restarted = Restarted {
                    copies: None,
                    kept,
                    guest: Some(stamp),
                };
                restore_restarted(&core, &restarted, None).await;
            })
            .expect("restored");
            next.settle();
            next
        };
        let mut next = reopen(restart.kept);
        assert_eq!(next.buffer("guest.txt"), "guest text");
        next.run("record again", move |core| async move {
            let target = record::restorable(&core).await.unwrap().unwrap();
            assert!(target.entry("guest.txt").is_some());
            assert!(record::save_now(&core, None).await.unwrap());
            let files = record::snapshots(&core).await.unwrap();
            assert_eq!(files.len(), 1);
            assert!(files[0].1.ends_with(format!("{stamp}.json")));
            assert!(
                core.services()
                    .store
                    .document::<SessionDoc>(session::doc::DOC)
                    .get()
                    .is_empty()
            );
        })
        .expect("recorded");
        drop(next);

        let mut scratch = reopen(Kept::Nothing);
        scratch
            .run("scratch restart", |core| async move {
                assert!(
                    core.read(|r| r.editor().buffers.by_name("guest.txt").is_none())
                        .unwrap()
                );
                let target = record::restorable(&core).await.unwrap().expect("last recording");
                assert!(target.entry("guest.txt").is_some());
            })
            .expect("still on scratch");
        drop(scratch);

        let old = dirs
            .state()
            .join(record::SNAPSHOT_DIR)
            .join(format!("{stamp}.json"));
        std::fs::write(&old, "{").unwrap();
        let mut failed = reopen(Kept::Session);
        let file = root.join("first.txt");
        failed
            .run("record after a failed restore", move |core| async move {
                assert!(record::resumed_session(&core).is_err());
                let view = core
                    .read(|r| {
                        let ed = r.editor();
                        ed.focused_view(ed.focused_frame().unwrap()).unwrap()
                    })
                    .unwrap();
                ned_core::files::visit::find(&core, view, &file, &CancelToken::never())
                    .await
                    .unwrap();
                assert!(record::save_now(&core, None).await.unwrap());
                assert_eq!(record::snapshots(&core).await.unwrap().len(), 2);
            })
            .expect("fresh slot");
        assert_eq!(std::fs::read_to_string(old).unwrap(), "{");
    }

    #[test]
    fn a_bare_or_second_editors_exit_leaves_the_terminal_histories() {
        for (bare, second, resumed) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
            (false, false, false),
        ] {
            let mut h = Harness::new(Default::default()).expect("editor");
            let file = h.update(|cx| {
                at_start(cx);
                let ed = cx.editor();
                if resumed {
                    ed.ext.insert(record::ResumedGuest(0));
                }
                let state = ed.ext.get::<Dirs>().unwrap().state();
                let path = state.join(session::doc::DOC).with_extension("json");
                let mut doc = ned_store::Document::<SessionDoc>::open(path).unwrap();
                doc.set(SessionDoc {
                    clean: resumed,
                    pid: if second {
                        ned_platform::test_tools::ALWAYS_RUNNING_PID
                    } else {
                        std::process::id()
                    },
                    ..SessionDoc::default()
                });
                doc.save().unwrap();
                let dir = state.join("terminals");
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("1-1-1.txt"), "output\n").unwrap();
                ed.ext.insert(crate::runtime::StartupInfo { safe: false, bare });
                runtime::leave(cx).unwrap();
                dir.join("1-1-1.txt")
            });
            h.settle();
            assert_eq!(file.exists(), bare || second || resumed);
        }
    }

    #[test]
    fn a_restore_during_the_restarts_recovery_write_is_refused_and_the_scratch_text_stays() {
        let mut h = server_without_display();
        h.update(|cx| {
            let scratch = cx.editor().buffers.by_name("scratch").expect("scratch");
            cx.edit(scratch).unwrap().replace(0..0, "notes").unwrap();
        });
        h.run("restore during the write", |core| async move {
            let captured = core.read(|r| record::capture(r.editor())).unwrap();
            let doc = record::finish(&core, captured);
            let restoring = restore_begins(&core);
            let mut reply = std::pin::pin!(frame_request(&core, true));
            assert!(futures_util::poll!(reply.as_mut()).is_pending());
            // Requests arrive in order, so this reply proves the restart is already waiting for the restore.
            assert_eq!(frame_request(&core, false).await.unwrap().status, "no_display");
            let (resume, worker) = hold_io(&core);
            let resume_clock = pause_clock();
            drop(restoring);
            while core.services().cpu.in_flight() < 2 {
                core.idle().await;
            }
            let err = session::restore::restore(&core, &doc)
                .await
                .expect_err("the restart records the session as it is");
            assert_eq!(
                err.to_string(),
                "Cannot restore the session while the editor restarts"
            );
            resume.send(()).unwrap();
            assert_eq!(reply.await.unwrap().status, "restarting");
            resume_clock();
            assert!(restarts(&core));
            assert!(session::restore::restore(&core, &doc).await.is_err());
            worker.await.unwrap();
        })
        .expect("restart answered");
        assert_eq!(h.buffer("scratch"), "notes");
    }

    fn restarted_server_without_display() -> (Harness, PathBuf) {
        let mut h = Harness::new(HarnessOpts {
            files: vec![("f".into(), "original".into())],
            cpu: Some(ned_base::PoolConfig {
                io_workers: 1,
                ..ned_base::PoolConfig::small()
            }),
            ..Default::default()
        })
        .expect("editor");
        h.keys("C-x C-f f RET").settle();
        let file = h.path("f");
        let copies = h.update(|cx| {
            at_start(cx);
            let root = recover::root(cx.editor()).unwrap();
            let copy = recover::Pending {
                name: "f".into(),
                file: Some(file),
                text: "recovered".into(),
                encoding: "UTF-8",
                bom: false,
                eol: ned_text::Eol::Lf,
                was: None,
                disk: recover::Disk::Bytes({
                    let ed = cx.editor();
                    let b = ed.buffers.by_name("f").unwrap();
                    ned_core::files::sync::state(ed, b)
                        .unwrap()
                        .fingerprint()
                        .unwrap()
                }),
            };
            recover::write_session(&root, &[copy], std::time::SystemTime::now()).unwrap()
        });
        h.send(ned_display::UiMsg::Display(ned_display::DisplayEvent::Missing {
            reason: "no display".into(),
        }));
        (h, copies)
    }

    #[test]
    fn a_slow_parked_file_does_not_hold_up_recovery() {
        let (mut h, copies) = restarted_server_without_display();
        h.settle();
        let path = h.path("slow");
        std::fs::write(&path, "clean").unwrap();
        h.run("restart", move |core| async move {
            let mut doc = record::finish(&core, core.read(|r| record::capture(r.editor())).unwrap());
            let mut slow = session::doc::BufferEntry {
                name: "slow".into(),
                kind: recipe::FILE.into(),
                ..Default::default()
            };
            recipe::record_path(&mut slow.data, "path", &path);
            doc.buffers.push(slow);
            let resume = Arc::new(tokio::sync::Notify::new());
            core.update(|cx| {
                let ed = cx.editor();
                let mut file = recipe::by_kind(ed, recipe::FILE).unwrap();
                let restore = file.restore;
                let resume = Arc::clone(&resume);
                file.restore = Rc::new(move |core, what| {
                    let wait = Arc::clone(&resume);
                    let read = restore(core, what);
                    Box::pin(async move {
                        wait.notified().await;
                        read.await
                    })
                });
                let unit = ed.units.open("slow-file");
                let mut reg = Registrar::new(ed, unit, ned_core::registry::OwnerClass::User);
                recipe::define(&mut reg, file);
            })
            .unwrap();
            let restarted = Restarted {
                copies: Some(copies),
                guest: None,
                kept: Kept::Frames(serde_json::to_string(&doc).unwrap()),
            };
            restore_restarted(&core, &restarted, Some(restore_begins(&core))).await;
            settle(&core).await;
            core.read(|r| {
                assert!(session::restore::placeholders(r.editor(), recipe::FILE).is_empty());
            })
            .unwrap();
            let id = core.read(|r| r.editor().buffers.by_name("f").unwrap()).unwrap();
            assert_eq!(text_of(&core, id), "recovered");
            resume.notify_one();
            let id = core
                .read(|r| r.editor().buffers.by_name("slow").unwrap())
                .unwrap();
            let loaded = session::restore::materialize(&core, id).await.unwrap();
            assert_eq!(text_of(&core, loaded), "clean");
        })
        .expect("recovery finished before the clean read");
    }

    #[test]
    fn restarts_asked_before_and_during_recovery_keep_the_unsaved_text() {
        use ned_platform::fs::rescue_format::{MANIFEST, parse_manifest};

        let (mut h, copies) = restarted_server_without_display();
        h.run("restart during the recovery", |core| async move {
            let restarted = Restarted {
                copies: Some(copies),
                guest: None,
                kept: Kept::Nothing,
            };
            // As `runtime::run_core` takes it, before the core takes its first command.
            let held = restore_begins(&core);
            let mut first = std::pin::pin!(frame_request(&core, true));
            assert!(futures_util::poll!(first.as_mut()).is_pending());
            settle(&core).await;
            let (resume, worker) = hold_io(&core);
            let resume_clock = pause_clock();
            let mut restoring = std::pin::pin!(restore_restarted(&core, &restarted, Some(held)));
            assert!(futures_util::poll!(restoring.as_mut()).is_pending());
            let mut second = std::pin::pin!(frame_request(&core, true));
            assert!(futures_util::poll!(second.as_mut()).is_pending());
            settle(&core).await;
            assert!(!restarts(&core), "both wait for the unsaved text");
            resume.send(()).unwrap();
            restoring.await;
            assert_eq!(first.await.unwrap().status, "restarting");
            assert_eq!(second.await.unwrap().status, "restarting");
            resume_clock();
            let restart = core
                .read(|r| r.editor().ext.get::<Ending>().unwrap().restart.clone().unwrap())
                .unwrap();
            let dir = restart
                .recovered
                .expect("the recovered text is kept for the next process");
            let copies = parse_manifest(&std::fs::read_to_string(dir.join(MANIFEST)).unwrap());
            assert_eq!(copies.len(), 1);
            assert_eq!(
                std::fs::read_to_string(dir.join(&copies[0].name)).unwrap(),
                "recovered"
            );
            worker.await.unwrap();
        })
        .expect("restart answered");
        assert_eq!(h.buffer("f"), "recovered");
    }

    #[test]
    fn an_exit_during_the_recovery_write_writes_one_set_of_copies() {
        let mut h = edited_file_with_one_io_worker();
        h.update(at_start);
        h.run("exit", |core| async move {
            let (resume, worker) = hold_io(&core);
            let resume_clock = pause_clock();
            let reply = ask(&core);
            core.update(|cx| assert!(server::end(cx, End::Unasked("SIGTERM"))))
                .unwrap();
            let err = reply.await.unwrap().expect_err("no restart");
            assert_eq!(err.to_string(), "The editor is exiting");
            resume.send(()).unwrap();
            worker.await.unwrap();
            runtime::exit_sequence(&core).await;
            resume_clock();
            let sessions = recover::sessions(&core).await;
            assert_eq!(sessions.len(), 1, "{sessions:?}");
            assert_eq!(sessions[0].copies.len(), 1);
        })
        .expect("the exit ended");
    }

    #[test]
    fn a_restart_waits_for_a_file_write_started_during_recovery() {
        use ned_core::redisplay::modeline::activity;

        let mut h = edited_file_with_one_io_worker();
        h.update(at_start);
        h.run("restart", |core| async move {
            let (resume, worker) = hold_io(&core);
            let resume_clock = pause_clock();
            let mut reply = ask(&core);
            while core.services().cpu.in_flight() < 2 {
                core.idle().await;
            }
            let (finish, writing) = tokio::sync::oneshot::channel();
            let mut save = std::pin::pin!(save::uncut(&core, writing));
            assert!(futures_util::poll!(save.as_mut()).is_pending());
            resume.send(()).unwrap();
            worker.await.unwrap();
            while core
                .read(|r| activity(r.editor(), "server.restart").is_some())
                .unwrap()
            {
                settle(&core).await;
            }
            assert!(reply.try_recv().is_err(), "the file write still runs");
            finish.send(()).unwrap();
            save.await.unwrap().unwrap();
            assert_eq!(reply.await.unwrap().unwrap(), server::Restarted::Restarting);
            resume_clock();
        })
        .expect("restart answered");
    }

    #[test]
    fn a_client_start_needs_one_successful_window_before_the_deadline() {
        use ned_core::view::frame::WindowSink;
        use ned_display::UiMsg;

        for opened in [None, Some(false), Some(true)] {
            let mut h = Harness::new(Default::default()).expect("editor");
            let ended = Rc::new(std::cell::Cell::new(false));
            let seen = ended.clone();
            h.update(|cx| {
                cx.editor().ext.insert(WindowSink(Arc::new(|_| {})));
                server::start_windowless(cx);
                cx.editor()
                    .ext
                    .insert(EndRequest(Rc::new(move |_, _| seen.set(true))));
                assert!(listener_ready(
                    cx,
                    Role::ClientFrame,
                    Ok(instance::PRIMARY.into())
                ));
            });
            h.advance(autostart::START_LIMIT / 2);
            assert!(!ended.get(), "the client has time to connect");
            if let Some(success) = opened {
                let (frame, attachment) = h.update(|cx| {
                    let frame = server::open_new_frame(cx, server::Frontend::Gui, None).unwrap();
                    (frame, cx.editor().frames[frame].attachment)
                });
                if success {
                    h.send(UiMsg::UiReady { frame, attachment });
                    h.update(|cx| server::detach(cx, frame));
                } else {
                    h.send(UiMsg::FrameFailed {
                        frame,
                        attachment,
                        reason: "display refused".into(),
                    });
                }
            }
            h.advance(autostart::START_LIMIT / 2);
            assert_eq!(ended.get(), opened != Some(true), "window result: {opened:?}");
        }
    }

    #[test]
    fn a_daemon_ends_when_its_listener_fails() {
        let mut h = crate::headless::Harness::new(Default::default()).expect("editor");
        let ended = Rc::new(std::cell::Cell::new(false));
        let seen = ended.clone();
        h.update(|cx| {
            cx.editor()
                .ext
                .insert(EndRequest(Rc::new(move |_, _| seen.set(true))));
            assert!(!listener_ready(cx, Role::Daemon, Err("unavailable".into())));
        });
        assert!(ended.get());
        assert!(h.buffer("Messages").contains("unavailable"));
    }
}
