// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::PathBuf;

use ned_base::{BufferId, CancelToken, FrameId, ViewId};

use super::{Frontend, current, open_frame};
use crate::cx::{AsyncCx, Cx};
use crate::files::visit;
use crate::runtime::TaskScope;
use crate::syntax::barrier;

/// The platform raises an existing window itself.
pub fn reopen(cx: &mut Cx<'_>) {
    if current(cx.editor()).is_some() {
        return;
    }
    if let Err(err) = open_frame(cx, Frontend::Gui, None) {
        cx.editor().message(err.to_string());
    }
}

/// Without a display, quit proceeds without questions.
pub fn asking_frame(cx: &mut Cx<'_>) -> Option<FrameId> {
    crate::prompt::buffer::exit_frame(cx.editor())
        .filter(|&frame| super::frontend_of(cx.editor(), frame).is_some())
        .or_else(|| current(cx.editor()))
        .or_else(|| open_frame(cx, Frontend::Gui, None).ok())
}

/// A second quit can arrive while waiting for writes or between two questions.
pub fn return_to_exit(ed: &mut crate::Editor) -> bool {
    if !super::exiting(ed) {
        return false;
    }
    if let Some(frame) = crate::prompt::buffer::exit_frame(ed) {
        let echo = &mut ed.frames[frame].echo;
        echo.message = None;
        if echo.away {
            echo.away = false;
            ed.routing_changed(crate::editor::RouteChange::Focus);
            crate::view::ops::focus_moved(ed, frame);
        }
        super::raise(ed, frame);
    }
    true
}

/// Return `None` after reopening so New Window doesn't open a second frame.
pub fn command_frame(cx: &mut Cx<'_>) -> Option<FrameId> {
    let frame = current(cx.editor());
    if frame.is_none() {
        reopen(cx);
    }
    frame
}

/// All files share one first-frame deadline. Only the final buffer waits for highlighting.
/// An interrupt cancels the whole batch, even before the first visit starts.
pub fn open_files(core: &AsyncCx, paths: Vec<PathBuf>, frame: Option<FrameId>) {
    let Ok(destination) = core.update(|cx| {
        let frame = match frame {
            Some(frame) => frame,
            None => super::client_frame(cx)
                .inspect_err(|err| cx.editor().message(err.to_string()))
                .ok()?,
        };
        let ed = cx.editor();
        let view = super::client_window(ed, frame)?;
        Some((view, ed.views.get(view)?.buffer))
    }) else {
        return;
    };
    let cancel = CancelToken::quit_scoped(&core.services().interrupt.quit);
    let visiting = core.clone();
    core.spawn(TaskScope::Detached, "open files", async move {
        visit_batch(&visiting, paths, destination, frame.is_some(), &cancel).await;
    });
}

async fn visit_batch(
    core: &AsyncCx,
    paths: Vec<PathBuf>,
    mut destination: Option<(ViewId, BufferId)>,
    dropped: bool,
    cancel: &CancelToken,
) {
    let Ok(held) = core.update(barrier::hold_first_frame) else {
        return;
    };
    let still_showing = |&(view, buffer): &(ViewId, BufferId)| {
        core.read(|r| {
            let ed = r.editor();
            // Another command may have taken the lane since dispatch or the previous file.
            ed.views.get(view).is_some_and(|v| v.buffer == buffer)
                && (!dropped
                    || (core.runtime().gate.open() && !crate::command::kbd_macro::replay_pending(ed)))
        })
        .unwrap_or(false)
    };
    for path in paths {
        if cancel.is_cancelled() {
            break;
        }
        destination = destination.filter(still_showing);
        let visited = if let Some((view, _)) = destination {
            let result = if dropped {
                visit::find_at(core, view, &path, None, cancel).await
            } else {
                visit::find(core, view, &path, cancel).await
            };
            result.inspect(|&buffer| destination = Some((view, buffer)))
        } else if dropped {
            visit::find_existing(core, &path, cancel).await
        } else {
            visit::find_noselect(core, &path, cancel).await
        };
        if cancel.is_cancelled() {
            break;
        }
        if let Err(err) = visited {
            let what = ned_platform::path::shown(&path).to_string();
            let _ = core.update(|cx| cx.editor().report_error(&what, &err));
        }
    }
    let shown = destination.filter(still_showing).map(|(_, buffer)| buffer);
    barrier::release_first_frame(core, held, Some(shown.into_iter().collect())).await;
}
