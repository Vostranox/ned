// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Even `WRITABLE` must respect `LOADING`. An edit during mode setup can interrupt a streaming load.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, Pos};
use ned_text::{SpanKeys, SpanProps};

use super::open_tx::{self, Caps, EditError};
use crate::buffer::BufferFlags;
use crate::editor::Editor;
use crate::list::editable;
use crate::registry::{RegisterError, Registrar};

pub fn loading_message(name: &str) -> String {
    format!("{name} is loading: it takes edits once its file is in")
}

pub fn check(ed: &mut Editor, b: BufferId, r: &Range<Pos>) -> Result<(), EditError> {
    check_edit(ed, b, r, "")
}

/// Pass the replacement text so single-line list fields can reject line breaks.
pub fn check_edit(ed: &mut Editor, b: BufferId, r: &Range<Pos>, text: &str) -> Result<(), EditError> {
    let caps = ed
        .buffers
        .get(b)
        .and_then(|buf| buf.open_tx())
        .map_or(Caps::empty(), |tx| tx.caps());
    check_range(ed, b, r, text, caps)
}

pub fn user_changes(ed: &mut Editor, b: BufferId, changes: &ned_text::ChangeSet) -> Result<(), EditError> {
    ed.flush(b);
    let buffer = ed.buffers.get(b).ok_or(EditError::NoBuffer)?;
    if !buffer.has_span_guards()
        && !buffer
            .flags
            .intersects(BufferFlags::READ_ONLY | BufferFlags::LOADING)
        && !editable::single_line_fields(buffer)
    {
        return Ok(());
    }
    for edit in changes.edits() {
        check_range(ed, b, &edit.at, &edit.text, Caps::empty())?;
    }
    Ok(())
}

pub fn user_range(ed: &mut Editor, b: BufferId, range: &Range<Pos>) -> Result<(), EditError> {
    check_range(ed, b, range, "", Caps::empty())
}

/// Changing the saved byte of every LF also affects breaks with no edit in the rope.
pub(crate) fn user_line_feeds(buffer: &crate::Buffer) -> Result<(), EditError> {
    let text = buffer.text();
    if buffer.has_span_guards()
        && buffer
            .spans()
            .runs(0..text.len())
            .any(|(range, props)| read_only(props) && text.line_of(range.start) != text.line_of(range.end))
    {
        return Err(text_read_only());
    }
    Ok(())
}

fn check_range(
    ed: &mut Editor,
    b: BufferId,
    r: &Range<Pos>,
    text: &str,
    caps: Caps,
) -> Result<(), EditError> {
    let buffer = ed.buffers.get(b).ok_or(EditError::NoBuffer)?;
    if buffer.flags.contains(BufferFlags::LOADING) {
        return Err(EditError::ReadOnly(Arc::from(loading_message(buffer.name()))));
    }
    if buffer.is_decrypted() {
        return Err(EditError::ReadOnly(Arc::from("Decrypted buffers are read-only")));
    }
    if caps.contains(Caps::WRITABLE) {
        return Ok(());
    }
    if buffer.flags.contains(BufferFlags::READ_ONLY) {
        return Err(EditError::ReadOnly(Arc::from(crate::files::marks::refusal(
            ed, b,
        ))));
    }
    if !text.is_empty() && editable::single_line_fields(buffer) && text.contains(['\n', '\r']) {
        return Err(text_read_only());
    }
    if !buffer.has_span_guards() {
        return Ok(());
    }
    // An insertion can inherit protection from either side.
    let read = if r.is_empty() {
        r.start.saturating_sub(1)..r.start + 1
    } else {
        r.clone()
    };
    open_tx::flush_reaching(ed, b, &read);
    let buffer = ed.buffers.get_mut(b).ok_or(EditError::NoBuffer)?;
    let spans = &*buffer.derived().spans;
    let refused = if r.is_empty() {
        insertion_refused(|p| spans.at(p), r.start) || !editable::allows_range(buffer, r)
    } else {
        spans
            .runs(r.clone())
            .any(|(range, props)| read_only(props) && range.start < r.end && r.start < range.end)
    };
    if refused {
        return Err(text_read_only());
    }
    Ok(())
}

fn text_read_only() -> EditError {
    EditError::ReadOnly(Arc::from("Text is read-only"))
}

/// Inside a read-only run, stickiness is irrelevant. At its edges only the rear sticks by default.
fn insertion_refused<'a>(at: impl Fn(Pos) -> Option<&'a SpanProps>, p: Pos) -> bool {
    let after = at(p).filter(|props| read_only(props));
    let before = p.checked_sub(1).and_then(&at).filter(|props| read_only(props));
    let inside = match (before, after) {
        (Some(a), Some(b)) => std::ptr::eq(a, b),
        _ => false,
    };
    inside
        || after.is_some_and(|props| props.sticky.front.contains(SpanKeys::READ_ONLY))
        || before.is_some_and(|props| !props.sticky.rear_nonsticky.contains(SpanKeys::READ_ONLY))
}

fn read_only(props: &SpanProps) -> bool {
    props.read_only == Some(true)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
