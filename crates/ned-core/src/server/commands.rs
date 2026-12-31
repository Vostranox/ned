// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::{BufferId, FrameId, ViewId};

use super::frames::{self, attached, close_frame, open_frame};
use super::{Frontend, WindowAction};
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdFlags, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};
use crate::view::{history, ops, pop::PopOrigin};

crate::declare_options! {
    /// Whether closing a window keeps ned running: on, the close button and `\[editor.exit]`
    /// close only their frame, asking nothing and keeping every buffer, and the last frame's tabs and windows
    /// come back in the next window (`ned FILE`, `ned -c`); `server.exit` ends ned with the exit questions.
    /// Off, closing the last window exits ned. A server started with `ned --daemon` is persistent whatever
    /// this says; an editor of its own (`ned-editor -Q`, `--safe`, or a `ned-editor` started while another was
    /// still starting) never is: its last window ends it. `init.lua`: `ned.opt.server.persistent =
    /// true`; in `settings.toml`: `persistent = true` under `[server]`.
    ///
    /// This setting also applies when `ned -c` starts the server with `--terminal`, `--class` or `--set`.
    /// Servers started with `ned-editor --daemon`, `--fg-daemon` or `server.autostart` are always persistent.
    pub PERSISTENT: bool = "server.persistent", default false, scopes GLOBAL;
}

pub(super) fn new(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    open_frame(cx, Frontend::Gui, Some(inv.buffer))
        .map(drop)
        .map_err(|err| CmdError::user(err.to_string()))
}

/// Keep the source intact until the destination has a native window.
pub(super) struct PopOut {
    frame: FrameId,
    source: ViewId,
    target: ViewId,
    buffer: BufferId,
}

impl PopOut {
    pub(super) fn commit(self, ed: &mut Editor, frame: FrameId) -> CmdResult {
        let Self {
            frame: original,
            source,
            target,
            buffer,
        } = self;
        if [source, target]
            .into_iter()
            .any(|view| ed.views.get(view).is_none_or(|v| v.buffer != buffer))
        {
            return Err(CmdError::user("The window changed while popping out"));
        }
        let origin = PopOrigin::of(ed, original, source)?;
        ed.flush(buffer);
        ops::copy_position(ed, source, target);
        match ops::delete(ed, source) {
            Ok(()) => {}
            Err(ops::WindowError::SoleWindow) => history::after_pop_out(ed, source),
            Err(err) => return Err(err.into()),
        }
        move_window(ed, original, buffer, source, target);
        ed.frames[frame].pop_origin = Some(Box::new(origin));
        Ok(())
    }
}

/// A pending move follows a visit only while both windows still show that visit.
pub(crate) fn visit_resolved(ed: &mut Editor, sources: &[ViewId], opening: BufferId, buffer: BufferId) {
    let Some(frames) = ed.ext.get_mut::<super::OpeningFrames>() else {
        return;
    };
    let mut targets = Vec::new();
    for frame in frames.0.values_mut() {
        let Some(WindowAction::PopOut(pop)) = &mut frame.action else {
            continue;
        };
        if pop.buffer == opening
            && sources.contains(&pop.source)
            && ed.views.get(pop.target).is_some_and(|v| v.buffer == opening)
        {
            pop.buffer = buffer;
            if !sources.contains(&pop.target) {
                targets.push(pop.target);
            }
        }
    }
    for target in targets {
        ed.show_buffer(target, buffer);
    }
}

pub(super) fn pop_out(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let buffer = crate::view::flushed_buffer_of(cx.editor(), inv.view)?;
    let frame = frames::open_new_frame(cx, Frontend::Gui, Some(buffer))
        .map_err(|err| CmdError::user(err.to_string()))?;
    let ed = cx.editor();
    let target = ed.frames[frame].tabs[0].selected;
    let pop = PopOut {
        frame: inv.frame,
        source: inv.view,
        target,
        buffer,
    };
    if let Some(opening) = super::pending(ed, frame) {
        opening.action = Some(WindowAction::PopOut(pop));
        ops::copy_position(ed, inv.view, target);
        return Ok(());
    }
    pop.commit(ed, frame).inspect_err(|_| frames::discard(cx, frame))
}

/// A pending visit or restore must finish in the new window even if the text is still loading.
fn move_window(ed: &mut Editor, frame: FrameId, buffer: BufferId, from: ViewId, to: ViewId) {
    crate::session::restore::move_position(ed, buffer, from, to);
    crate::files::visit::move_opening(ed, buffer, from, to);
    crate::edit_session::move_jump(ed, from, to);
    crate::compare::session::move_view(ed, frame, buffer, from, to);
}

pub(super) fn pop_in(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let Some(origin) = ed.frames.get(inv.frame).and_then(|f| f.pop_origin.clone()) else {
        ed.message("This frame was not popped out");
        return Ok(());
    };
    let original = origin
        .frame
        .filter(|f| *f != inv.frame && ed.frames.contains_key(*f));
    let dest = original
        .or_else(|| frames::current_except(ed, Some(inv.frame)))
        .ok_or_else(|| CmdError::user("The original frame is gone and no other frame is open"))?;
    let source = ops::selected(ed, inv.frame).ok_or(ops::WindowError::NoWindow)?;
    let buffer = crate::view::flushed_buffer_of(ed, source)?;
    let target = original
        .and_then(|f| origin.reopen(cx, f, source))
        .or_else(|| ops::selected(cx.editor(), dest))
        .ok_or(ops::WindowError::NoWindow)?;
    let ed = cx.editor();
    ops::select(ed, target)?;
    if ed.views[target].buffer != buffer {
        crate::view::tab::before_change(ed, dest);
    }
    // A sole window may be dedicated. Returning its buffer is an explicit replacement.
    let restored = ed.show_buffer(target, buffer);
    ops::copy_position(ed, source, restored);
    move_window(ed, inv.frame, buffer, source, restored);
    let echo = &mut ed.frames[dest].echo;
    echo.away = !echo.prompts.is_empty();
    if super::quick_hidden(ed, dest) {
        super::quick_toggle(cx)?;
    } else {
        frames::attach(cx, dest, Frontend::Gui);
    }
    frames::discard(cx, inv.frame);
    let ed = cx.editor();
    raise(ed, dest);
    if original.is_none() {
        ed.message("The original frame is gone. Returned the buffer to the last-used frame.");
    }
    Ok(())
}

pub(super) fn delete(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    close_frame(cx, inv.frame)
        .map(drop)
        .map_err(|err| CmdError::user(err.to_string()))
}

pub(super) fn other(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let shown: Vec<FrameId> = attached(ed)
        .into_iter()
        .filter(|frame| !super::quick_hidden(ed, *frame))
        .collect();
    let next = step(&shown, inv.frame, inv.prefix.numeric())
        .ok_or_else(|| CmdError::user("There is no other frame"))?;
    let shown = ed
        .frames
        .get(next)
        .and_then(|frame| frame.tab())
        .and_then(|tab| ed.views.get(tab.selected))
        .and_then(|view| ed.buffers.get(view.buffer))
        .map_or_else(|| "the other frame".to_owned(), |b| b.name().to_string());
    raise(ed, next);
    ed.message(format!(
        "Raising the window of {shown}; select it with the window manager if it stays behind"
    ));
    Ok(())
}

/// Wait for the window's focus report before routing keys to it.
/// On Wayland the UI can only request attention.
pub fn raise(ed: &mut Editor, frame: FrameId) {
    let Some(raised) = ed.frames.get_mut(frame) else {
        return;
    };
    raised.raise = raised.raise.wrapping_add(1);
}

pub(super) fn step(shown: &[FrameId], from: FrameId, count: i64) -> Option<FrameId> {
    let len = i64::try_from(shown.len()).ok().filter(|len| *len > 1)?;
    let at = shown.iter().position(|f| *f == from).map_or(0, |i| i as i64);
    let index = usize::try_from((i128::from(at) + i128::from(count)).rem_euclid(i128::from(len))).ok()?;
    shown.get(index).copied()
}

pub(super) fn suspend(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let frame = cx
        .editor()
        .frames
        .get_mut(inv.frame)
        .ok_or_else(|| CmdError::user("No frame to suspend"))?;
    frame.minimize = frame.minimize.wrapping_add(1);
    Ok(())
}

type SyncCommand = fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult;

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let commands: [(&str, &str, SyncCommand); 6] = [
        (
            "frame.new",
            "Open a new window (frame) showing the current buffer.",
            new,
        ),
        (
            "frame.delete",
            "Close this window (frame); the sole one only when ned keeps running without windows.",
            delete,
        ),
        (
            "frame.other",
            "Raise the next window (frame); it is selected once it has the focus.",
            other,
        ),
        (
            "window.pop_out",
            "Move the current window's buffer to a new frame, keeping point and scroll. Close the old window \
             or show its previous buffer if it is the only window.",
            pop_out,
        ),
        (
            "window.pop_in",
            "Return the current buffer from a popped-out frame and close that frame. Reopen its original \
             window position when possible. Otherwise use the last-worked window in the original frame, \
             or in the most recently used other frame if the original has closed.",
            pop_in,
        ),
        ("frame.suspend", "Minimize this window (frame).", suspend),
    ];
    for (name, doc, run) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Sync(run)).with_flags(CmdFlags::NO_REPEAT))?;
    }
    Ok(())
}
