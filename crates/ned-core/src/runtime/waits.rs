// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only the newest waiting request reachable in a frame advertises the cancel key there.
//! Taking it back leaves the quit generation alone. The entry belongs to the request and
//! can outlive the waiting command. Its callback must run without scripts or events.

use std::rc::Rc;
use std::sync::Arc;

use ned_base::{CancelToken, FrameId, ViewId};
use ned_display::{Key, KeySeq};

use crate::command::{CmdError, Invocation};
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::keymap::describe::KeyNames;
use crate::keymap::layer::GLOBAL_MAP;
use crate::redisplay::modeline::RunningNotice;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WaitId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    TakenBack,
    Exiting,
    Restarting,
}

/// Return false if already done so the key reaches the next request.
pub type OnEnd = Rc<dyn Fn(&mut Cx<'_>, Ended) -> bool>;

pub struct Wait {
    /// The frame whose presses reach it; `None` for every frame.
    pub frame: Option<FrameId>,
    pub source: &'static str,
    /// The notice without the key, or none for a silent wait.
    pub text: Option<String>,
    pub key: Option<KeySeq>,
    pub ended: OnEnd,
}

struct Entry {
    id: WaitId,
    frame: Option<FrameId>,
    key: Option<KeySeq>,
    notice: Option<(String, RunningNotice)>,
    ended: OnEnd,
}

#[derive(Default)]
struct Stack {
    last: u64,
    entries: Vec<Entry>,
}

fn overlap(a: Option<FrameId>, b: Option<FrameId>) -> bool {
    a.is_none() || b.is_none() || a == b
}

fn notice(text: &str, key: Option<&KeySeq>) -> Arc<str> {
    match key {
        Some(key) => format!("{text} ({key} to cancel)").into(),
        None => text.into(),
    }
}

/// Use the global binding when the view sends its keys to a program.
pub fn key(ed: &Editor, view: ViewId) -> Option<KeySeq> {
    const QUIT: &str = "keyboard.quit_dwim";
    let mut keys = KeyNames::in_view(ed, view);
    keys.bound_sequence(QUIT)
        .or_else(|| keys.bound_sequence_in(GLOBAL_MAP, QUIT))
}

/// Register last in the turn, after every step that can fail.
pub fn push(cx: &mut Cx<'_>, wait: Wait) -> WaitId {
    let Wait {
        frame,
        source,
        text,
        key,
        ended,
    } = wait;
    let notice = text.map(|text| {
        let work = RunningNotice::begin(cx, source, text.as_str().into());
        (text, work)
    });
    let ed = cx.editor();
    let stack = ed.ext.get_or_default::<Stack>();
    stack.last += 1;
    let id = WaitId(stack.last);
    stack.entries.push(Entry {
        id,
        frame,
        key,
        notice,
        ended,
    });
    // The frame may be gone since the command began.
    frames_changed(ed);
    name_keys(ed);
    id
}

/// Only take back a request if the press did nothing else.
pub fn take(cx: &mut Cx<'_>, frame: FrameId) -> bool {
    while let Some(id) = newest(cx.editor(), frame).map(|entry| entry.id) {
        if end(cx, id, Ended::TakenBack) {
            cx.editor().message("Cancelled");
            return true;
        }
    }
    false
}

pub fn reaches(ed: &Editor, frame: FrameId) -> bool {
    newest(ed, frame).is_some()
}

pub fn names(ed: &Editor, frame: FrameId, key: Key) -> bool {
    newest(ed, frame)
        .filter(|entry| entry.notice.is_some())
        .and_then(|entry| entry.key.as_ref())
        .is_some_and(|named| *named.keys() == [key])
}

/// Move waits from deleted or parked frames so their cancel keys remain reachable.
pub(crate) fn frames_changed(ed: &mut Editor) {
    let Some(focused) = ed.focused_frame() else {
        return;
    };
    let homeless = |ed: &Editor, frame: Option<FrameId>| {
        frame.is_some_and(|f| f != focused && crate::server::frontend_of(ed, f).is_none())
    };
    let Some(mut stack) = ed.ext.remove::<Stack>() else {
        return;
    };
    let mut moved = false;
    for entry in &mut stack.entries {
        if homeless(ed, entry.frame) {
            entry.frame = Some(focused);
            entry.key = ed.focused_view(focused).and_then(|view| key(ed, view));
            moved = true;
        }
    }
    ed.ext.insert(stack);
    if moved {
        name_keys(ed);
    }
}

pub fn leave(cx: &mut Cx<'_>, id: WaitId) {
    remove(cx.editor(), id);
}

pub(crate) fn end_all(cx: &mut Cx<'_>, why: Ended) {
    while let Some(id) = cx
        .editor()
        .ext
        .get::<Stack>()
        .and_then(|stack| stack.entries.last())
        .map(|entry| entry.id)
    {
        end(cx, id, why);
    }
}

/// Keep API cancellation without letting quit cancel the wait or changing the parent token.
pub fn own_token(inv: &Invocation) -> Result<CancelToken, CmdError> {
    let own = inv.cancel.child();
    // Detached before the check, so a quit from another thread is either seen here or never.
    own.detach();
    own.check()?;
    Ok(own)
}

type Left = Box<dyn Fn(&mut Cx<'_>) + Send>;

/// Runs when the waiting future ends or is dropped, before another task can start delivery.
/// A drop inside an editor borrow queues the callback for the core instead.
#[must_use = "dropping the guard says that nobody waits any more"]
pub struct EntryGuard {
    core: AsyncCx,
    left: Option<Left>,
}

impl EntryGuard {
    /// `left` must do nothing if the request has already ended.
    pub fn new(cx: &Cx<'_>, left: impl Fn(&mut Cx<'_>) + Send + 'static) -> Self {
        Self {
            core: cx.core(),
            left: Some(Box::new(left)),
        }
    }
}

impl Drop for EntryGuard {
    fn drop(&mut self) {
        if let Some(left) = self.left.take()
            && self.core.update(&left).is_err()
        {
            self.core.services().core.apply("waits", left);
        }
    }
}

fn newest(ed: &Editor, frame: FrameId) -> Option<&Entry> {
    let entries = &ed.ext.get::<Stack>()?.entries;
    entries.iter().rev().find(|e| overlap(e.frame, Some(frame)))
}

fn end(cx: &mut Cx<'_>, id: WaitId, why: Ended) -> bool {
    remove(cx.editor(), id).is_some_and(|ended| ended(cx, why))
}

fn remove(ed: &mut Editor, id: WaitId) -> Option<OnEnd> {
    let entries = &mut ed.ext.get_mut::<Stack>()?.entries;
    let at = entries.iter().position(|e| e.id == id)?;
    let entry = entries.remove(at);
    if let Some((_, notice)) = entry.notice {
        notice.end(ed);
    }
    name_keys(ed);
    Some(entry.ended)
}

fn name_keys(ed: &mut Editor) {
    let Some(stack) = ed.ext.remove::<Stack>() else {
        return;
    };
    for (i, entry) in stack.entries.iter().enumerate() {
        let Some((label, work)) = &entry.notice else {
            continue;
        };
        let named = !stack.entries[i + 1..]
            .iter()
            .any(|newer| overlap(newer.frame, entry.frame));
        let text = notice(label, entry.key.as_ref().filter(|_| named));
        let only = entry.frame.map(|frame| (frame, label.as_str().into()));
        work.set(ed, text, only);
    }
    ed.ext.insert(stack);
    crate::session::restore::waits_changed(ed);
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
