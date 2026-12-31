// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Remap diagnostics before publishing each batch so the snapshot matches its text.
//! Earlier commands and events must read through [`current`] or [`unmerged`].

use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, Version};
use smallvec::SmallVec;

use super::is_command_checker;
use super::store::{DiagSnapshot, DiagSource, Diagnostic, map_set};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::event::bus::{Scope, Subscription};
use crate::event::kinds::EventKind;
use crate::registry::{RegisterError, Registrar};
use crate::value::{Callback, Handle, Value};

/// Edits already move decorations. Only replacement and rollback need a redraw event.
pub const CHANGED: &str = "diagnostics.changed";

pub fn changed_kind() -> EventKind {
    EventKind::Feature(Arc::from(CHANGED))
}

/// Stops a command checker already running when a server claims the buffer.
pub const CLAIMED: &str = "diagnostics.claimed";

/// A failed server can no longer supply diagnostics. Resume automatic checks.
pub const RELEASED: &str = "diagnostics.released";

/// Remove registered checkers' diagnostics but preserve sets published under other names.
pub fn claim(cx: &mut Cx<'_>, b: BufferId, src: DiagSource) {
    let ed = cx.editor();
    ed.diagnostics.claim(b, src);
    let checked: SmallVec<[DiagSource; 2]> = ed
        .diagnostics
        .sources(b)
        .filter(|s| is_command_checker(ed, s))
        .cloned()
        .collect();
    if !checked.is_empty() {
        for checker in checked {
            ed.diagnostics.replace(b, checker, None, Vec::new());
        }
        cx.emit(changed_kind(), Some(b), Vec::new());
    }
    cx.emit(EventKind::Feature(Arc::from(CLAIMED)), Some(b), Vec::new());
}

/// `None` means the current text, including uncommitted edits. Returns false if the buffer
/// is gone or the change log no longer reaches `at`.
pub fn publish(
    cx: &mut Cx<'_>,
    b: BufferId,
    src: DiagSource,
    at: Option<Version>,
    mut set: Vec<Diagnostic>,
) -> bool {
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get(b) else {
        return false;
    };
    let now = buffer.version();
    if let Some(at) = at.filter(|&at| at != now) {
        let Some(changes) = buffer.changes().since(at) else {
            return false;
        };
        map_set(&mut set, &changes);
    }
    let len = buffer.text().len();
    for d in &mut set {
        d.range = d.range.start.min(len)..d.range.end.min(len);
    }
    // Keep unversioned sets following only later edits. Earlier edits in the open transaction
    // are already reflected in their ranges.
    ed.diagnostics.replace(b, src, at.map(|_| now), set);
    cx.emit(changed_kind(), Some(b), Vec::new());
    true
}

pub fn clear(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if ed.diagnostics.sources(b).next().is_none() {
        return;
    }
    ed.diagnostics.clear_buffer(b);
    cx.emit(changed_kind(), Some(b), Vec::new());
}

pub fn current(ed: &mut Editor) -> Arc<DiagSnapshot> {
    settle(ed);
    ed.diagnostics.snapshot()
}

/// Code actions need original items even when two reports share a display row.
pub fn unmerged(ed: &mut Editor, b: BufferId) -> Vec<Arc<[Diagnostic]>> {
    settle(ed);
    ed.diagnostics.unmerged(b)
}

/// Wait for commit before assigning a version to sets that include pending edits.
fn settle(ed: &mut Editor) {
    if ed.diagnostics.is_empty() {
        return;
    }
    let behind: SmallVec<[BufferId; 4]> = ed
        .diagnostics
        .buffers()
        .filter(|&b| {
            ed.buffers.get(b).is_some_and(|buffer| {
                buffer.open_tx().is_none() && ed.diagnostics.behind(b, buffer.version())
            })
        })
        .collect();
    for b in behind {
        if let Some(buffer) = ed.buffers.get(b) {
            ed.diagnostics.remap(b, buffer.version(), buffer.changes());
        }
    }
}

fn killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, crate::command::CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        let store = &mut cx.editor().diagnostics;
        store.clear_buffer(*b);
        store.release(*b);
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.background("diagnostics.remap", |cx| settle(cx.editor()));
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferKilled,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(killed)),
        owner: reg.unit(),
    });
    Ok(())
}
