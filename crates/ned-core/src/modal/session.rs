// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Insert sessions. Entering an inserting state from a command state records the session start at the
//! primary cursor of the window showing the buffer. The start is a plain character index, so the
//! session's own edits do not move it, even when deleting text before it.
//! On leaving insert, only the primary cursor gets an inactive mark, and only if its index changed.

use ned_base::{AnchorId, BufferId, Pos};
use ned_text::{Gravity, Selection, Text};

use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

pub(crate) fn begin(ed: &mut Editor, buffer: BufferId) {
    abandon(ed, buffer);
    let Some(view) = ed.view_showing(buffer) else {
        return;
    };
    ed.flush(buffer);
    let head = ed.views[view].sels.primary().head;
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    b.modal.insert_start = Some(char_index(b.text(), head));
}

pub(crate) fn end(ed: &mut Editor, buffer: BufferId) {
    let Some(start) = take(ed, buffer) else {
        return;
    };
    let Some(view) = ed.view_showing(buffer) else {
        return;
    };
    ed.flush(buffer);
    let Some(text) = ed.buffers.get(buffer).map(|b| b.text()) else {
        return;
    };
    if char_index(text, ed.views[view].sels.primary().head) == start {
        return;
    }
    let rope = text.rope();
    let start: Pos = rope.char_to_byte(start.min(rope.len_chars()));
    crate::select::ops::deactivate(ed, view);
    let sels = &mut ed.views[view].sels;
    let primary = *sels.primary();
    let index = sels.primary_index();
    sels.set(
        index,
        Selection {
            mark: Some(start),
            ..primary
        },
    );
    if let Some(old) = primary.mark {
        push_mark_ring(ed, buffer, old);
    }
    push_global(ed, buffer, start);
}

pub(crate) fn abandon(ed: &mut Editor, buffer: BufferId) {
    take(ed, buffer);
}

fn take(ed: &mut Editor, buffer: BufferId) -> Option<usize> {
    ed.buffers.get_mut(buffer)?.modal.insert_start.take()
}

fn char_index(text: &Text, at: Pos) -> usize {
    let rope = text.rope();
    rope.byte_to_char(at.min(rope.len_bytes()))
}

fn push_mark_ring(ed: &mut Editor, buffer: BufferId, at: usize) {
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let anchor = b.derived().anchors.create(at, Gravity::Left);
    if let Some(dropped) = b.marks.push(anchor) {
        b.derived().anchors.release(dropped);
    }
}

fn push_global(ed: &mut Editor, buffer: BufferId, at: usize) {
    if ed.jumps.iter().next().is_some_and(|(b, _)| b == buffer) {
        return;
    }
    let Some(anchor) = ed
        .buffers
        .get_mut(buffer)
        .map(|b| b.derived().anchors.create(at, Gravity::Left))
    else {
        return;
    };
    if let Some((owner, dropped)) = ed.jumps.push(buffer, anchor) {
        release(ed, owner, dropped);
    }
}

fn release(ed: &mut Editor, buffer: BufferId, anchor: AnchorId) {
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().anchors.release(anchor);
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
