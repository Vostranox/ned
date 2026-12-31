// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A persistent server parks its last main frame for the next window.
//! Detached frames stay in `Editor::frames` but redisplay omits them.
//! With only a parked frame, redisplay must keep the UI loop alive without a window.

mod commands;
mod frames;
mod lifecycle;
mod quick;
mod restart;

use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, ErrorKind, FrameId, ViewId};
use ned_display::{CorePhase, DisplayEvent};
use tokio::sync::oneshot;

pub(crate) use self::commands::visit_resolved;
pub use self::commands::{PERSISTENT, raise};
pub(crate) use self::frames::defer_frame;
pub use self::frames::{
    CloseError, Closed, NoDisplay, attach, attached, client_frame, client_window, close_frame, current,
    detach, discard, focus_frame, frontend_of, has_other_window, main_frame, open_frame, open_new_frame,
    park, parked, raise_if_unfocused, set_activation_token, take_activation_token,
};
use self::frames::{Display, state, state_mut};
pub use self::lifecycle::{asking_frame, command_frame, open_files, reopen, return_to_exit};
pub use self::quick::{
    QUICK_CLASS, QUICK_TERMINAL_AUTOHIDE, QUICK_TERMINAL_FRAME_OPTIONS, QUICK_TERMINAL_KEY,
    QUICK_TERMINAL_NAME, QUICK_TERMINAL_POSITION, QUICK_TERMINAL_SIZE, focus_left as quick_focus_left,
    hidden as quick_hidden, key_pressed as quick_key_pressed, leave_quick_terminal, quick_frame, quick_spec,
    terminal_exited, toggle_now as quick_toggle,
};
pub(crate) use self::quick::{hiding as quick_hiding, recorded};
pub use self::restart::{
    RestartReply, Restarted, StopApproval, commit_restart, exit_begun, exit_declined, exiting,
    recovery_write_ended, restart, restart_command, restart_failed, restart_underway,
};
pub(crate) use self::restart::{restore_over, saving_restart};
use crate::command::{CmdError, CmdResult, cancellable};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::option::opt;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::TaskScope;
use crate::term::PreparedTerminal;

#[derive(Default)]
struct OpeningFrames(std::collections::HashMap<FrameId, OpeningFrame>);

struct OpeningFrame {
    restored: bool,
    action: Option<WindowAction>,
    replies: Vec<oneshot::Sender<CmdResult>>,
}

/// Closing the window before its surface is ready must cancel the move or terminal launch.
enum WindowAction {
    PopOut(commands::PopOut),
    Terminal(OpeningTerminal),
}

impl OpeningFrame {
    fn take(ed: &mut Editor, frame: FrameId) -> Option<Self> {
        ed.ext.get_mut::<OpeningFrames>()?.0.remove(&frame)
    }

    fn listen(&mut self) -> oneshot::Receiver<CmdResult> {
        let (tx, rx) = oneshot::channel();
        self.replies.push(tx);
        rx
    }

    fn finish(self, ed: &mut Editor, result: &CmdResult) {
        if let Some(WindowAction::Terminal(terminal)) = self.action {
            ed.kill_buffer(terminal.prepared.buffer);
        }
        for reply in self.replies {
            let _ = reply.send(result.clone());
        }
    }
}

struct OpeningTerminal {
    view: ViewId,
    prepared: PreparedTerminal,
    cancel: CancelToken,
}

struct TerminalWindow {
    frame: FrameId,
    attachment: u64,
}

impl OpeningTerminal {
    fn start(self, cx: &mut Cx<'_>, frame: FrameId) -> CmdResult {
        let ed = cx.editor();
        if ed.focused_view(frame) != Some(self.view)
            || ed
                .views
                .get(self.view)
                .is_none_or(|v| v.buffer != self.prepared.buffer)
            || !self.cancel.commit()
        {
            ed.kill_buffer(self.prepared.buffer);
            return Err(CmdError::Cancelled);
        }
        let attachment = ed.frames[frame].attachment;
        let buffer = self.prepared.buffer;
        (self.prepared.launch)(cx)?;
        if let Some(b) = cx.editor().buffers.get_mut(buffer) {
            b.ext.insert(TerminalWindow { frame, attachment });
        }
        Ok(())
    }
}

pub(crate) fn native_windows(ed: &Editor) -> bool {
    ed.ext.get::<crate::view::frame::WindowSink>().is_some()
}

/// Headless frames are ready at attachment.
fn opening(ed: &mut Editor, frame: FrameId, restored: bool) {
    if native_windows(ed) {
        ed.ext
            .get_or_default::<OpeningFrames>()
            .0
            .entry(frame)
            .or_insert_with(|| OpeningFrame {
                restored,
                action: None,
                replies: Vec::new(),
            });
    }
}

fn pending(ed: &mut Editor, frame: FrameId) -> Option<&mut OpeningFrame> {
    ed.ext.get_mut::<OpeningFrames>()?.0.get_mut(&frame)
}

pub fn wait_for_window(ed: &mut Editor, frame: FrameId) -> Option<oneshot::Receiver<CmdResult>> {
    Some(pending(ed, frame)?.listen())
}

/// Attachment lets redisplay request a native window. The request can still fail.
pub fn window_ready(ed: &Editor, frame: FrameId) -> bool {
    frontend_of(ed, frame).is_some()
        && !quick_hidden(ed, frame)
        && !ed
            .ext
            .get::<OpeningFrames>()
            .is_some_and(|frames| frames.0.contains_key(&frame))
}

pub(crate) fn terminal_pending(ed: &Editor, frame: FrameId) -> bool {
    ed.ext
        .get::<OpeningFrames>()
        .and_then(|frames| frames.0.get(&frame))
        .is_some_and(|opening| matches!(opening.action, Some(WindowAction::Terminal(_))))
}

pub fn launch_on_open(
    cx: &mut Cx<'_>,
    frame: FrameId,
    view: ViewId,
    prepared: PreparedTerminal,
    cancel: CancelToken,
) -> CmdResult {
    let terminal = OpeningTerminal {
        view,
        prepared,
        cancel: cancel.clone(),
    };
    let Some(opening) = pending(cx.editor(), frame) else {
        return terminal.start(cx, frame);
    };
    opening.action = Some(WindowAction::Terminal(terminal));
    // The RPC future goes away on cancellation. The window may never answer.
    let ready = opening.listen();
    cx.spawn(TaskScope::Detached, "opening terminal", move |core| {
        Box::pin(async move {
            if cancellable(&cancel, ready).await.is_err() {
                core.update_unborrowed(|cx| {
                    if terminal_pending(cx.editor(), frame) {
                        discard(cx, frame);
                    }
                });
            }
        })
    });
    Ok(())
}

fn cancel_opening(ed: &mut Editor, frame: FrameId) {
    if let Some(opening) = OpeningFrame::take(ed, frame) {
        let err = CmdError::failed(ErrorKind::Io, &"Window closed before opening");
        opening.finish(ed, &Err(err));
    }
}

/// Events queued for a window before it closed cannot affect a later window of the same frame.
pub fn matches_attachment(ed: &Editor, frame: FrameId, attachment: u64) -> bool {
    ed.frames.get(frame).is_some_and(|f| f.attachment == attachment) && frontend_of(ed, frame).is_some()
}

pub(crate) fn window_result(cx: &mut Cx<'_>, frame: FrameId, attachment: u64, result: Result<(), String>) {
    fn window_error(ed: &mut Editor, why: &dyn std::fmt::Display) -> CmdError {
        ed.message(format!("Cannot open window: {why}"));
        CmdError::failed(ErrorKind::Io, why)
    }

    let ed = cx.editor();
    if !matches_attachment(ed, frame, attachment) {
        return;
    }
    let mut opening = OpeningFrame::take(ed, frame);
    let restored = opening.as_ref().is_some_and(|o| o.restored);
    let result = match result {
        Err(why) => Err(window_error(ed, &why)),
        Ok(()) => match opening.as_mut().and_then(|o| o.action.take()) {
            Some(WindowAction::PopOut(pop)) => pop.commit(ed, frame).map_err(|err| window_error(ed, &err)),
            Some(WindowAction::Terminal(terminal)) => terminal.start(cx, frame),
            None => Ok(()),
        },
    };
    if let Some(opening) = opening {
        opening.finish(cx.editor(), &result);
    }
    if result.is_ok() {
        state_mut(cx.editor()).awaiting_first_window = false;
    } else if restored {
        park(cx, frame);
    } else {
        discard(cx, frame);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Frontend {
    Gui,
}

#[derive(Clone, Debug)]
pub enum End {
    /// The session ends. When the system can still cancel, confirm only after writing all copies.
    SessionEnding(Option<std::sync::mpsc::SyncSender<()>>),
    /// Skip questions but still try to write recovery copies before shutdown unless running with `-Q`.
    Unasked(&'static str),
    /// Call [`finish_exit`] after writing recovery copies.
    Exit(CancelToken),
    /// The binary must call [`commit_restart`] or [`restart_failed`] after preparation.
    Restart {
        id: u64,
        cancel: CancelToken,
        /// Work named in the editor or launcher confirmation.
        approved: Option<StopApproval>,
    },
}

pub type Ender = dyn Fn(&mut Cx<'_>, End);

#[derive(Clone)]
pub struct EndRequest(pub Rc<Ender>);

impl std::fmt::Debug for EndRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EndRequest")
    }
}

/// All windowless exit calls wait for the same recovery write.
struct PendingExit {
    cancel: CancelToken,
    replies: Vec<oneshot::Sender<CmdResult>>,
}

impl PendingExit {
    fn answer(self, result: &CmdResult) {
        for reply in self.replies {
            let _ = reply.send(result.clone());
        }
    }
}

/// Neither sessions nor recovery copies keep uncommitted list edits.
pub fn check_list_edits(ed: &mut Editor, action: &str) -> CmdResult {
    let lists = crate::list::editable::unwritten_lists(ed);
    if lists.is_empty() {
        return Ok(());
    }
    let names = lists
        .iter()
        .filter_map(|(id, _)| ed.buffers.get(*id))
        .map(|b| b.name().as_ref())
        .collect::<Vec<_>>()
        .join(", ");
    Err(CmdError::user(format!(
        "Commit or abort the edits in {names} before {action}"
    )))
}

/// The reply confirms that every unsaved document has a recovery copy.
pub fn ask_exit(cx: &mut Cx<'_>) -> Result<oneshot::Receiver<CmdResult>, CmdError> {
    let (reply, answer) = oneshot::channel();
    let ed = cx.editor();
    if let Some(pending) = ed.ext.get_mut::<PendingExit>() {
        pending.replies.push(reply);
        return Ok(answer);
    }
    if restart_underway(ed) {
        return Err(CmdError::user("The editor is restarting"));
    }
    if ed.ending() || exiting(ed) {
        return Err(CmdError::user("The editor is exiting"));
    }
    let request = ed
        .ext
        .get::<EndRequest>()
        .cloned()
        .ok_or_else(|| CmdError::user("This editor cannot exit by itself"))?;
    check_list_edits(ed, "exiting")?;
    exit_begun(cx);
    let cancel = CancelToken::quit_scoped(&cx.services().interrupt.quit);
    cx.editor().ext.insert(PendingExit {
        cancel: cancel.clone(),
        replies: vec![reply],
    });
    (request.0)(cx, End::Exit(cancel));
    Ok(answer)
}

/// Only the task that checked the copies and closed the documents can confirm an exit.
/// A signal may already have answered the callers and stopped the write.
pub fn finish_exit(cx: &mut Cx<'_>, leave: impl FnOnce(&mut Cx<'_>) -> CmdResult) {
    let Some(pending) = cx.editor().ext.remove::<PendingExit>() else {
        return;
    };
    let result = pending
        .cancel
        .check()
        .map_err(CmdError::from)
        .and_then(|()| leave(cx));
    if result.is_err() {
        exit_declined(cx);
    }
    pending.answer(&result);
}

pub fn end(cx: &mut Cx<'_>, how: End) -> bool {
    let Some(request) = cx.editor().ext.get::<EndRequest>().cloned() else {
        return false;
    };
    if matches!(how, End::Unasked(_)) {
        exit_begun(cx);
    }
    (request.0)(cx, how);
    true
}

/// Pending commands may finish after this point but can no longer open or commit edits.
pub fn decide_end(cx: &mut Cx<'_>) {
    cx.editor().set_phase(CorePhase::Exiting);
    cx.gate().close();
    if let Some(pending) = cx.editor().ext.remove::<PendingExit>() {
        pending.cancel.cancel();
        pending.answer(&Err(CmdError::user(
            "The editor is exiting, recovery not confirmed",
        )));
    }
}

pub fn persistent(ed: &Editor) -> bool {
    let (daemon, secondary) = state(ed).map_or((false, false), |s| (s.daemon, s.secondary));
    daemon || (!secondary && opt(ed, PERSISTENT, BufferId::default(), ViewId::default()))
}

pub fn daemon(ed: &Editor) -> bool {
    state(ed).is_some_and(|s| s.daemon)
}

pub fn serve_as_daemon(cx: &mut Cx<'_>) {
    state_mut(cx.editor()).daemon = true;
    start_windowless(cx);
}

pub fn start_windowless(cx: &mut Cx<'_>) {
    for frame in attached(cx.editor()) {
        detach(cx, frame);
    }
    state_mut(cx.editor()).awaiting_first_window = true;
}

/// A failed window never counts, but a successful one can already have been closed.
pub fn awaiting_first_window(ed: &Editor) -> bool {
    state(ed).is_some_and(|s| s.awaiting_first_window)
}

/// Clients cannot reach a secondary instance, so parking its last frame would strand its buffers.
pub fn serve_as_secondary(ed: &mut Editor) {
    state_mut(ed).secondary = true;
}

pub fn secondary(ed: &Editor) -> bool {
    state(ed).is_some_and(|s| s.secondary)
}

pub fn display_missing(ed: &Editor) -> Option<Arc<str>> {
    match state(ed).map(|s| &s.display) {
        Some(Display::Missing(reason) | Display::Lost(reason)) => Some(Arc::clone(reason)),
        _ => None,
    }
}

/// A destroyed window cannot ask exit questions. If no end handler is installed,
/// `false` tells the core to stop its loop.
pub fn window_lost(cx: &mut Cx<'_>, frame: FrameId) -> bool {
    let ed = cx.editor();
    // Destruction carries no consent to stop a surviving quick terminal, even while hidden.
    if attached(ed).into_iter().any(|other| other != frame) || persistent(ed) {
        detach(cx, frame);
        return true;
    }
    end(cx, End::Unasked("the window was destroyed"))
}

/// A windowless server can still serve API clients and restart on a client's display.
pub fn display_event(cx: &mut Cx<'_>, event: DisplayEvent) {
    let (what, lost, reason) = match event {
        DisplayEvent::Missing { reason } => ("No display", false, reason),
        DisplayEvent::Lost { reason } => ("The display was lost", true, reason),
    };
    let text = format!("{what}: {reason}");
    tracing::warn!(target: "ned_core", "{text}; ned runs without windows until server.restart opens them on a display");
    state_mut(cx.editor()).display = if lost {
        Display::Lost(reason)
    } else {
        Display::Missing(reason)
    };
    if lost && !persistent(cx.editor()) && end(cx, End::Unasked("the display was lost")) {
        return;
    }
    for frame in attached(cx.editor()) {
        frames::park_or_delete(cx, frame);
    }
    cx.editor().message(text);
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    commands::install(reg)?;
    quick::install(reg)
}

#[cfg(test)]
pub(crate) mod tests;
