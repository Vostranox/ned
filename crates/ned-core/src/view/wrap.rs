// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Word wrap without truncation enables visual-line mode. The lighter and key remaps share [`visual_line`].
//! Vertical motion follows wrapped rows even without the remaps.
//! Check each window separately. A narrow split can wrap while another view of the buffer truncates.

use std::collections::HashMap;
use std::ops::Range;

use ned_base::{BufferId, Pos, ViewId};
use ned_layout::{Doc, ViewLayout};
use ned_text::{Goal, Text};
use smallvec::SmallVec;

use super::buffer_of;
use super::view::{TRUNCATE_LINES, WORD_WRAP, with_layout};
use crate::command::{
    Args, CmdError, CmdFlags, CmdResult, CommandDef, CommandKind, Handler, Invocation, Prefix,
};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::keymap::{KeyCtx, Predicate};
use crate::kill;
use crate::option::store::set_now;
use crate::option::{OptScope, SetRequest, Source, opt};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

pub const VISUAL_LINE: &str = "view.visual_line";

const KILL_VISUAL_LINE: &str = "edit.kill_visual_line";

/// Columns of overlap for `view.scroll_left` and `view.scroll_right` without a prefix.
const SCROLL_KEEP: u32 = 2;

fn set_buffer_opt(cx: &mut Cx<'_>, buffer: BufferId, name: &str, value: Option<bool>) -> CmdResult {
    let option = cx
        .editor()
        .reg
        .options
        .id(name)
        .ok_or_else(|| CmdError::user(format!("{name} is not defined")))?;
    let request = SetRequest {
        option,
        scope: OptScope::Buffer(buffer),
        value: value.map(Value::Bool),
        source: Source::Session,
    };
    set_now(cx, request).map_err(|err| CmdError::user(err.to_string()))
}

fn toggled(prefix: Prefix, now: bool) -> bool {
    match prefix {
        Prefix::None => !now,
        _ => prefix.numeric() > 0,
    }
}

pub fn visual_line(ed: &Editor, buffer: BufferId, view: ViewId) -> bool {
    opt(ed, WORD_WRAP, buffer, view) && !opt(ed, TRUNCATE_LINES, buffer, view)
}

fn visual_line_key(ctx: &KeyCtx<'_>) -> bool {
    ctx.view()
        .is_some_and(|view| visual_line(ctx.editor(), ctx.buffer(), view))
}

fn set_truncation(cx: &mut Cx<'_>, buffer: BufferId, on: bool) -> CmdResult {
    set_buffer_opt(cx, buffer, TRUNCATE_LINES.name, Some(on))?;
    if !on {
        for v in cx.editor().views.values_mut().filter(|v| v.buffer == buffer) {
            v.layout.set_hscroll(0);
        }
    }
    Ok(())
}

fn toggle_truncate_lines(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let buffer = buffer_of(ed, inv.view)?;
    let on = toggled(inv.prefix, opt(ed, TRUNCATE_LINES, buffer, inv.view));
    set_truncation(cx, buffer, on)?;
    cx.editor().message(format!(
        "Truncate long lines {}",
        if on { "enabled" } else { "disabled" }
    ));
    Ok(())
}

fn toggle_word_wrap(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let buffer = buffer_of(ed, inv.view)?;
    let on = toggled(inv.prefix, opt(ed, WORD_WRAP, buffer, inv.view));
    set_buffer_opt(cx, buffer, WORD_WRAP.name, Some(on))?;
    cx.editor().message(format!(
        "Word wrapping {}",
        if on { "enabled" } else { "disabled" }
    ));
    Ok(())
}

/// The flag is false when a negative prefix reverses the direction.
fn scroll_step(prefix: Prefix, width: u32) -> (u32, bool) {
    match prefix {
        Prefix::None => (width.saturating_sub(SCROLL_KEEP).max(1), true),
        _ => {
            let n = prefix.numeric();
            (u32::try_from(n.unsigned_abs()).unwrap_or(u32::MAX), n >= 0)
        }
    }
}

/// Keep point inside the margins so automatic horizontal scrolling won't undo the scroll.
fn scroll_sideways(cx: &mut Cx<'_>, inv: &Invocation, left: bool) -> CmdResult {
    let ed = cx.editor();
    let closed = || CmdError::user(super::WINDOW_CLOSED);
    super::flushed_buffer_of(ed, inv.view)?;
    let head = ed.views[inv.view].sels.primary().head;
    let to = with_layout(ed, inv.view, |layout, doc| {
        let width = layout.text_cols();
        let (step, as_asked) = scroll_step(inv.prefix, width);
        let hscroll = if left == as_asked {
            layout.hscroll().saturating_add(step).min(u32::MAX - width)
        } else {
            layout.hscroll().saturating_sub(step)
        };
        layout.scroll_sideways(doc, head, hscroll)
    })
    .ok_or_else(closed)?;
    if let (Some(to), Some(v)) = (to, cx.editor().views.get_mut(inv.view)) {
        let i = v.sels.primary_index();
        let mut s = *v.sels.primary();
        s.head = to;
        s.goal = None;
        v.sels.set(i, s);
    }
    Ok(())
}

fn scroll_left(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    scroll_sideways(cx, inv, true)
}

fn scroll_right(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    scroll_sideways(cx, inv, false)
}

fn visual_line_mode(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let buffer = buffer_of(ed, inv.view)?;
    let on = toggled(inv.prefix, visual_line(ed, buffer, inv.view));
    set_buffer_opt(cx, buffer, WORD_WRAP.name, Some(on))?;
    if on {
        set_truncation(cx, buffer, false)?;
    }
    cx.editor().message(format!(
        "Visual-Line mode {} in current buffer",
        if on { "enabled" } else { "disabled" }
    ));
    Ok(())
}

type KillRanges = HashMap<Pos, Result<Range<Pos>, CmdError>>;

/// Resolve all ranges on the original rows, before a later cursor can shorten or rewrap them.
fn kill_ends(ed: &mut Editor, view: ViewId, count: Option<i64>) -> Option<KillRanges> {
    super::flushed_buffer_of(ed, view).ok()?;
    let sels = ed.views.get(view)?.sels.as_slice();
    let heads: SmallVec<[Pos; 8]> = sels.iter().map(|s| s.head).collect();
    with_layout(ed, view, |layout, doc| {
        let len = doc.len();
        let mut ends = HashMap::with_capacity(heads.len());
        for head in heads {
            let kill = match count {
                Some(n) => RowKill::To(row_start(layout, doc, head, n, len)),
                None => {
                    let text = doc.text();
                    let line = text.line_of(head);
                    let end = layout.visual_bounds(doc, head).1;
                    // At a line break the next visible row can be past a whole fold.
                    let next = if end == text.line_range(line).end {
                        text.line_range(line.saturating_add(1)).start
                    } else {
                        row_start(layout, doc, head, 1, len)
                    };
                    RowKill::Row { end, next }
                }
            };
            ends.insert(head, visual_kill_range(doc.text(), head, kill));
        }
        ends
    })
}

fn row_start(layout: &mut ViewLayout, doc: &Doc<'_>, head: Pos, n: i64, len: Pos) -> Pos {
    let n = i32::try_from(n).unwrap_or(if n < 0 { i32::MIN + 1 } else { i32::MAX });
    let moved = layout.move_visual(doc, head, Some(Goal::Column(0)), n);
    match moved.moved.cmp(&n) {
        std::cmp::Ordering::Equal => moved.pos,
        _ if n > 0 => len,
        _ => 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowKill {
    Row { end: Pos, next: Pos },
    To(Pos),
}

/// Include the wrapping blank or the last character of a split word. At row end, kill to the next row.
fn visual_kill_range(text: &Text, head: Pos, kill: RowKill) -> Result<Range<Pos>, CmdError> {
    let other = match kill {
        RowKill::To(to) => to,
        RowKill::Row { end, next } if end <= head => next.max(head),
        RowKill::Row { end, next } => {
            let at_end = text.chunks(end..text.len()).next().and_then(|c| c.bytes().next());
            match at_end {
                None | Some(b'\n' | b'\r') => end,
                Some(b' ' | b'\t') => text.grapheme_next(end),
                Some(_) => next.max(end),
            }
        }
    };
    if head >= text.len() && other >= head {
        return Err(CmdError::user("End of buffer"));
    }
    Ok(head.min(other)..head.max(other))
}

fn kill_visual_line(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let count = inv.prefix.is_given().then(|| inv.prefix.numeric());
    let mut ends = kill_ends(cx.editor(), inv.view, count).unwrap_or_default();
    kill::kill_each(cx, inv, count.is_some_and(|n| n <= 0), |s| {
        let head = s.selection().head;
        let b = s.buffer();
        let Some(buffer) = s.cx().editor().buffers.get(b) else {
            return Ok(None);
        };
        let overlap = || CmdError::user(crate::select::each::OVERLAP);
        let range = ends.remove(&head).ok_or_else(overlap)??;
        let text = buffer.text();
        if range.end > text.len()
            || text.floor_char_boundary(range.start) != range.start
            || text.floor_char_boundary(range.end) != range.end
        {
            return Err(overlap());
        }
        Ok(Some(range))
    })
}

type Command = (
    &'static str,
    &'static str,
    fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult,
);

const COMMANDS: &[Command] = &[
    (
        "view.toggle_truncate_lines",
        "Toggle whether long lines of the buffer are truncated instead of wrapped.",
        toggle_truncate_lines,
    ),
    (
        "view.toggle_word_wrap",
        "Toggle whether long lines of the buffer wrap at word boundaries.",
        toggle_word_wrap,
    ),
    (
        "view.scroll_left",
        "Scroll the window's text left by its width minus two columns (or N), keeping point in view.",
        scroll_left,
    ),
    (
        "view.scroll_right",
        "Scroll the window's text right by its width minus two columns (or N), keeping point in view.",
        scroll_right,
    ),
    (
        "view.visual_line_mode",
        "Toggle visual-line mode: long lines wrap at words and the line keys act on rows.",
        visual_line_mode,
    ),
    (
        KILL_VISUAL_LINE,
        "Kill the rest of the row at every cursor (its line break at the end of a line).",
        kill_visual_line,
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::keymap::map::define_predicate(reg, VISUAL_LINE, Predicate::Key(visual_line_key))?;
    for &(name, doc, run) in COMMANDS {
        let def = CommandDef::anywhere(name, doc, Handler::Sync(run));
        let def = if name == KILL_VISUAL_LINE {
            // Consecutive kills append to one kill-ring entry, as with `edit.kill_line`.
            CommandDef {
                kind: CommandKind::PerSelection,
                ..def
                    .with_flags(CmdFlags::KILL | CmdFlags::REQUIRES_WRITABLE)
                    .on_text()
            }
        } else {
            def
        };
        reg.command(def)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_kills_include_wrapped_text_and_stop_at_line_breaks() {
        let text = Text::from("one two three\nnext\n");
        let word = Text::from("abcdefghij\n");
        let row = |end, next| RowKill::Row { end, next };
        for (source, head, kill, expected) in [
            (&text, 0, row(7, 8), 0..8),
            (&text, 7, row(7, 8), 7..8),
            (&text, 9, row(13, 14), 9..13),
            (&text, 13, row(13, 14), 13..14),
            (&word, 0, row(4, 5), 0..5),
            (&word, 7, row(10, 11), 7..10),
            (&text, 2, RowKill::To(14), 2..14),
            (&text, 16, RowKill::To(8), 8..16),
        ] {
            assert_eq!(
                visual_kill_range(source, head, kill).ok(),
                Some(expected),
                "at {head}"
            );
        }
        assert!(visual_kill_range(&text, text.len(), row(text.len(), text.len())).is_err());
    }
}
