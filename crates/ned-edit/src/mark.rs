// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Mark and region commands. Extending a selection moves the mark and leaves point in place.
//! Only the primary cursor contributes to the mark rings. Extending a selection skips the push.

use std::ops::Range;

use ned_base::{Pos, ViewId};
use ned_core::command::{
    ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation, Prefix,
};
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::prompt::buffer::input_start;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops;
use ned_core::select::shape::RegionShape;
use ned_core::value::Value;
use ned_text::{RegionState, Selection, SelectionSet, Text};

use crate::motion::{TextSyntax, paragraph_targets, per_selection, start_of_line};

fn set_mark(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    match inv.prefix {
        Prefix::None => ops::set_mark(cx, inv),
        Prefix::Universal(n) if n >= 2 => {
            let ed = cx.editor();
            constructor(ed, inv, |_, s| Some(s.head));
            ed.message("Mark set");
            Ok(())
        }
        _ => ops::pop_to_mark(cx, inv.view),
    }
}

fn exchange(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    ops::exchange(cx, inv)
}

fn pop(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    ops::pop_to_mark(cx, inv.view)
}

pub(crate) fn active_range(sels: &SelectionSet) -> Option<Range<Pos>> {
    if !sels.region.is_active() {
        return None;
    }
    ops::nonempty_region(sels).map(|(_, range)| range)
}

pub(crate) fn has_active_region(ed: &Editor, view: ViewId) -> bool {
    ed.views
        .get(view)
        .is_some_and(|v| active_range(&v.sels).is_some())
}

fn extending(ed: &Editor, inv: &Invocation) -> bool {
    ed.views.get(inv.view).is_some_and(|v| {
        v.sels.region.is_active() || (inv.last == Some(inv.command) && v.sels.primary().mark.is_some())
    })
}

fn constructor(ed: &mut Editor, inv: &Invocation, mark_of: impl FnMut(&Text, &mut Selection) -> Option<Pos>) {
    set_marks(ed, inv, true, mark_of);
}

fn set_marks(
    ed: &mut Editor,
    inv: &Invocation,
    push: bool,
    mut mark_of: impl FnMut(&Text, &mut Selection) -> Option<Pos>,
) {
    let Some(b) = ed.views.get(inv.view).map(|v| v.buffer) else {
        return;
    };
    ed.flush(b);
    let Some(text) = ed.buffers.get(b).map(|b| b.text().clone()) else {
        return;
    };
    let start = input_start(ed, inv.view).unwrap_or(0);
    let old = *ed.views[inv.view].sels.primary();
    let sels = &mut ed.views[inv.view].sels;
    sels.update(|_, s| {
        if let Some(mark) = mark_of(&text, s) {
            s.mark = Some(mark.max(start));
        }
        s.head = s.head.max(start);
    });
    sels.set_rect(false);
    sels.set_region(RegionState::Active);
    if let Some(at) = sels.primary().mark.filter(|_| push) {
        ops::push_mark(ed, b, old.mark, at);
    }
}

fn extend(ed: &mut Editor, inv: &Invocation, mut extend: impl FnMut(&Text, Pos, Pos) -> Pos) {
    let Some(b) = ed.views.get(inv.view).map(|v| v.buffer) else {
        return;
    };
    ed.flush(b);
    let Some(text) = ed.buffers.get(b).map(|b| b.text().clone()) else {
        return;
    };
    let start = input_start(ed, inv.view).unwrap_or(0);
    let sels = &mut ed.views[inv.view].sels;
    sels.update(|_, s| {
        let mark = s.mark.unwrap_or(s.head);
        s.mark = Some(extend(&text, mark, s.head).max(start));
    });
    sels.set_rect(false);
    sels.set_region(RegionState::Active);
}

/// An explicit count overrides the default direction away from the cursor.
fn select_word(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let Some(syntax) = TextSyntax::of(ed, inv.buffer) else {
        return Ok(());
    };
    let given = inv.prefix.is_given().then(|| inv.prefix.numeric());
    if extending(ed, inv) {
        extend(ed, inv, |_, mark, head| {
            let n = given.unwrap_or(if mark < head { -1 } else { 1 });
            syntax.forward_word(mark, n)
        });
    } else {
        let n = inv.prefix.numeric();
        constructor(ed, inv, |_, s| Some(syntax.forward_word(s.head, n)));
    }
    Ok(())
}

fn line_mark(text: &Text, at: Pos, n: i64) -> Pos {
    let line = i64::from(text.line_of(at)).saturating_add(n);
    let start = start_of_line(text, line);
    let end = text.line_range(text.line_of(start)).end;
    if start == end && end < text.len() {
        return start_of_line(text, line.saturating_add(1));
    }
    end
}

pub(crate) fn mark_line(text: &Text, head: Pos) -> Range<Pos> {
    let start = text.line_range(text.line_of(head)).start;
    start..line_mark(text, start, 0)
}

/// Count one fewer line from a line start because selecting an empty line already took its break.
pub(crate) fn extend_line(text: &Text, mark: Pos, head: Pos, n: i64) -> Pos {
    let steps = i64::try_from(n.unsigned_abs().max(1)).unwrap_or(i64::MAX);
    let line = i64::from(text.line_of(mark));
    if mark < head {
        return start_of_line(text, line.saturating_sub(steps));
    }
    let at_line_start = text.line_range(text.line_of(mark)).start == mark;
    line_mark(text, mark, if at_line_start { steps - 1 } else { steps })
}

fn select_line(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let n = inv.prefix.numeric();
    let Some(v) = ed.views.get(inv.view) else {
        return Ok(());
    };
    let active = v.sels.region.is_active();
    let grows = ops::active_region(&v.sels, v.sels.primary()).is_some();
    let shape = ed
        .buffers
        .get(v.buffer)
        .and_then(|b| b.ext.get::<RegionShape>().copied());
    let side = |text: &Text, head: Pos, line: u32| shape.and_then(|shape| (shape.line)(text, head, line));
    set_marks(ed, inv, !grows, |text, s| {
        match s.mark.filter(|&m| active && m != s.head) {
            Some(mark) => {
                let to = extend_line(text, mark, s.head, n);
                Some(side(text, s.head, text.line_of(to)).map_or(to, |part| to.clamp(part.start, part.end)))
            }
            None => match side(text, s.head, text.line_of(s.head)) {
                Some(part) => {
                    s.head = part.start;
                    Some(part.end)
                }
                None => {
                    let line = mark_line(text, s.head);
                    s.head = line.start;
                    Some(line.end)
                }
            },
        }
    });
    Ok(())
}

/// Select through the next line start so typing also replaces the line break.
fn whole_lines(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let active = ed.views.get(inv.view).is_some_and(|v| v.sels.region.is_active());
    set_marks(ed, inv, !active, |text, sel| {
        let region = sel.range().filter(|r| active && !r.is_empty());
        let first = region.as_ref().map_or(sel.head, |r| r.start);
        let last = region.as_ref().map_or(sel.head, |r| r.end);
        let start = text.line_range(text.line_of(first)).start;
        sel.head = start_of_line(text, i64::from(text.line_of(last)) + 1);
        Some(start)
    });
    if let Some(view) = ed.views.get_mut(inv.view) {
        view.sels.set_region(RegionState::Temporary);
    }
    Ok(())
}

fn select_paragraph(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = inv.prefix.numeric();
    if n == 0 {
        return Err(CmdError::user("Cannot mark zero paragraphs"));
    }
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let Some(syntax) = TextSyntax::of(ed, inv.buffer) else {
        return Ok(());
    };
    if extending(ed, inv) {
        extend(ed, inv, |_, mark, _| syntax.forward_paragraph(mark, n));
        return Ok(());
    }
    // Cursors in one paragraph share its scans (`paragraph_targets`).
    let Some(v) = ed.views.get(inv.view) else {
        return Ok(());
    };
    let heads: Vec<Pos> = v.sels.as_slice().iter().map(|s| s.head).collect();
    let mut ends = paragraph_targets(&syntax, &heads, n).into_iter();
    let mut back: Option<(Pos, Pos)> = None;
    constructor(ed, inv, |_, s| {
        let end = ends.next().unwrap_or(s.head);
        let start = match back {
            Some((from, to)) if from == end => to,
            _ => syntax.forward_paragraph(end, n.saturating_neg()),
        };
        back = Some((end, start));
        s.head = start;
        Some(end)
    });
    Ok(())
}

/// Push point after the old mark so the first pop returns to the original cursor position.
fn select_buffer(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let ed = cx.editor();
    let Some(b) = ed.views.get(inv.view).map(|v| v.buffer) else {
        return Ok(());
    };
    ed.flush(b);
    let Some(end) = ed.buffers.get(b).map(|b| b.text().len()) else {
        return Ok(());
    };
    let start = input_start(ed, inv.view).unwrap_or(0);
    let (head, mark, region) = match args.get(0) {
        Some(ArgValue::Bool(true) | ArgValue::Value(Value::Bool(true))) => {
            (end, start, RegionState::Temporary)
        }
        _ => (start, end, RegionState::Active),
    };
    let old = *ed.views[inv.view].sels.primary();
    let sels = &mut ed.views[inv.view].sels;
    sels.update(|_, s| {
        s.head = head;
        s.mark = Some(mark);
    });
    sels.set_rect(false);
    sels.set_region(region);
    ops::push_mark(ed, b, old.mark, old.head);
    ops::push_mark(ed, b, Some(old.head), mark);
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [crate::SyncCommand; 7] = [
        (
            "mark.set",
            "Set the mark at every cursor and activate the region; again, toggle it. \\[prefix.universal]: pop the mark.",
            set_mark,
        ),
        (
            "mark.exchange",
            "Exchange point and mark at every cursor and activate the region.",
            exchange,
        ),
        (
            "mark.pop",
            "Jump to the mark and rotate the buffer's mark ring.",
            pop,
        ),
        (
            "select.word",
            "Mark the next N words; again, mark one more word away from the cursor.",
            select_word,
        ),
        (
            "select.whole_lines",
            "Select the current lines including their line breaks, extending by a line on repeat.",
            whole_lines,
        ),
        (
            "select.line",
            "Mark the cursor's line; with an active region, extend it by N lines at the mark.",
            select_line,
        ),
        (
            "select.paragraph",
            "Mark the paragraph at the cursor; again, extend the region by N paragraphs.",
            select_paragraph,
        ),
    ];
    reg.command(per_selection(CommandDef::anywhere(
        "select.buffer",
        "Select the whole buffer with the cursor at the start. A true argument puts the cursor at the end and lets a plain motion end the selection.",
        Handler::Sync(select_buffer),
    ).with_flags(CmdFlags::SELECTION_VARIANT)))?;
    for (name, doc, handler) in commands {
        reg.command(per_selection(CommandDef::anywhere(
            name,
            doc,
            Handler::Sync(handler),
        )))?;
    }
    Ok(())
}
