// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Kill ring commands. Consecutive kills of the same shape append or, for backward kills, prepend.
//! In prompts, `Floor` confines kills to the input and suppresses errors at its edges.

use std::ops::Range;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, Pos};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{
    ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, DelSel, Handler, Invocation,
};
use ned_core::cx::{AsyncCx, Cx, Reentrant};
use ned_core::editor::Editor;
use ned_core::kill;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_lang::syntax::CharCursor;
use ned_text::Text;
use smallvec::SmallVec;

use crate::delete::{Edge, Floor, blanks_after};
use crate::motion::{BEGINNING, END, TextSyntax, per_selection, start_of_line};

fn line_of(text: &Text, head: Pos) -> i64 {
    i64::from(text.line_of(head))
}

pub(crate) fn kill_line_range(text: &Text, head: Pos, count: Option<i64>) -> Result<Range<Pos>, Edge> {
    let head = CharCursor::new(text).snap(head);
    if let Some(n) = count {
        let to = start_of_line(text, line_of(text, head).saturating_add(n));
        return Ok(head.min(to)..head.max(to));
    }
    if head >= text.len() {
        return Err(Edge::at(head, END));
    }
    let end = text.line_range(text.line_of(head)).end;
    if blanks_after(text, head) >= end {
        return Ok(head..start_of_line(text, line_of(text, head) + 1));
    }
    Ok(head..end)
}

/// Backward kills include the break before the first killed line and leave the current line's break.
pub(crate) fn kill_whole_line_range(text: &Text, head: Pos, n: i64) -> Result<Range<Pos>, Edge> {
    let line = line_of(text, head);
    let current = text.line_range(text.line_of(head));
    if n > 0 && head >= text.len() && current.start >= text.len() {
        return Err(Edge::at(head, END));
    }
    if n < 0 && head == 0 && current.end == 0 {
        return Err(Edge::at(head, BEGINNING));
    }
    Ok(match n {
        0 => current,
        n if n > 0 => current.start..start_of_line(text, line.saturating_add(n)),
        n => {
            let above = line.saturating_add(n).saturating_add(1);
            let start = if above <= 0 {
                0
            } else {
                text.line_range(u32::try_from(above - 1).unwrap_or(0)).end
            };
            start..current.end
        }
    })
}

pub(crate) fn line_above_range(text: &Text, head: Pos) -> Option<Range<Pos>> {
    let line = line_of(text, head);
    (line > 0).then(|| start_of_line(text, line - 1)..start_of_line(text, line))
}

/// The numeric count, or `None` without a prefix. An explicit count of one targets the next line start.
fn raw_count(inv: &Invocation) -> Option<i64> {
    inv.prefix.is_given().then(|| inv.prefix.numeric())
}

/// Resolve targets before the first cut. A later cursor can consume
/// part or all of an earlier cursor's range. Scanning again from that new
/// position would reach past the intended word, expression or character.
pub(crate) fn kill_from_point(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    backward: bool,
    mut range_of: impl FnMut(&mut Editor, BufferId, Pos) -> Result<Option<Range<Pos>>, CmdError>,
) -> CmdResult {
    let ed = cx.editor();
    let b = ned_core::view::flushed_buffer_of(ed, inv.view)?;
    let count = ed.views[inv.view].sels.len();
    let mut planned = SmallVec::<[_; 1]>::with_capacity(count);
    for i in 0..count {
        inv.cancel.check()?;
        let head = ed.views[inv.view].sels.as_slice()[i].head;
        planned.push(range_of(ed, b, head));
    }
    kill::kill_planned(cx, inv, backward, &planned)
}

fn kill_line(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let count = raw_count(inv);
    let backward = count.is_some_and(|n| n <= 0);
    let floor = Floor::of(cx.editor(), inv.view);
    kill_from_point(cx, inv, backward, |ed, b, head| {
        let Some(buf) = ed.buffers.get(b) else {
            return Ok(None);
        };
        floor.bound(kill_line_range(buf.text(), head, count))
    })
}

fn kill_whole_line(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = inv.prefix.numeric();
    let floor = Floor::of(cx.editor(), inv.view);
    kill_from_point(cx, inv, n < 0, |ed, b, head| {
        let Some(buf) = ed.buffers.get(b) else {
            return Ok(None);
        };
        floor.bound(kill_whole_line_range(buf.text(), head, n))
    })
}

/// Append as if killing forward from the start of the previous line.
fn kill_line_above(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let floor = Floor::of(ed, inv.view);
    let b = ned_core::view::flushed_buffer_of(ed, inv.view)?;
    let text = ed.buffers.get(b).ok_or(CmdError::Cancelled)?.text();
    let ranges: Vec<_> = ed.views[inv.view]
        .sels
        .as_slice()
        .iter()
        .map(|sel| line_above_range(text, sel.head).and_then(|range| floor.cut(range)))
        .collect();
    kill::kill_heads(cx, inv, false, |s| {
        let range = ranges[s.index()].clone();
        if let Some(range) = &range {
            // Start the cut here so repeated kills append in command order.
            s.set_head(range.start);
            if s.last_edit_index()
                .is_some_and(|i| ranges[i].as_ref() == Some(range))
            {
                return Ok(None);
            }
        }
        Ok(range)
    })
}

fn kill_word(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    kill_words(cx, inv, inv.prefix.numeric())
}

fn kill_word_backward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    kill_words(cx, inv, inv.prefix.numeric().saturating_neg())
}

fn kill_words(cx: &mut Cx<'_>, inv: &Invocation, n: i64) -> CmdResult {
    let floor = Floor::of(cx.editor(), inv.view);
    kill_from_point(cx, inv, n < 0, |ed, b, head| {
        let Some(syntax) = TextSyntax::of(ed, b) else {
            return Ok(None);
        };
        Ok(floor.cut(word_range(&syntax, head, n)))
    })
}

fn word_range(syntax: &TextSyntax, head: Pos, n: i64) -> Range<Pos> {
    let head = crate::delete::deletion_head(&syntax.text, head, n);
    let to = syntax.forward_word(head, n);
    head.min(to)..head.max(to)
}

fn has_selection(core: &AsyncCx, inv: &Invocation) -> Result<bool, Reentrant> {
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        crate::mark::has_active_region(ed, inv.view)
    })
}

fn selection_only(args: &Args) -> Option<bool> {
    match args.get(0) {
        None => Some(false),
        Some(ArgValue::Value(Value::Bool(b)) | ArgValue::Bool(b)) => Some(*b),
        _ => None,
    }
}

fn kill_region(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        match selection_only(&args) {
            Some(required) if !required || has_selection(&core, &inv)? => kill::kill(&core, &inv).await,
            _ => Ok(()),
        }
    })
}

fn copy_region(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        match selection_only(&args) {
            Some(false) => kill::copy(&core, &inv).await,
            Some(true) if has_selection(&core, &inv)? => kill::copy_keep_selection(&core, &inv).await,
            _ => Ok(()),
        }
    })
}

fn copy_line(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { kill::copy_lines(&core, &inv).await })
}

fn kill_region_or_line(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if has_selection(&core, &inv)? {
            return kill::kill(&core, &inv).await;
        }
        core.update(|cx| kill_line(cx, &inv, &Args::default()))?
    })
}

fn yank(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { kill::yank(&core, &inv).await })
}

/// Leave writability checks to yank because a terminal sends the paste to its program.
fn paste(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if let Some(term) = core.read(|r| ned_core::term::TerminalText::of(r.editor(), inv.buffer))? {
            return (term.paste)(core, inv).await;
        }
        let command = core
            .read(|r| r.editor().reg.commands.id("edit.yank"))?
            .ok_or_else(|| CmdError::user("edit.yank is unavailable"))?;
        run_nested(&core, &inv, command, inv.origin, None).await
    })
}

type KillCommand = (&'static str, &'static str, Handler, CmdFlags, Option<DelSel>);

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let kills = CmdFlags::KILL | CmdFlags::REQUIRES_WRITABLE;
    let yanks = CmdFlags::YANK | CmdFlags::REQUIRES_WRITABLE;
    let commands: [KillCommand; 12] = [
        (
            "edit.kill_region",
            "Kill the text between mark and point at every cursor. Pass true to require a visible selection.",
            Handler::Async(kill_region),
            kills | CmdFlags::SELECTION_VARIANT,
            None,
        ),
        (
            "edit.copy_region",
            "Copy the text between mark and point at every cursor to the kill ring and the clipboard. \
             Pass true to require and keep a visible selection.",
            Handler::Async(copy_region),
            CmdFlags::SELECTION_VARIANT,
            None,
        ),
        (
            "edit.copy_line",
            "Copy each cursor's line, including its line break if present, to the kill ring and clipboard.",
            Handler::Async(copy_line),
            CmdFlags::empty(),
            None,
        ),
        (
            "clipboard.copy",
            "Copy the text between mark and point at every cursor to the clipboard and the kill ring. \
             Pass true to require and keep a visible selection.",
            Handler::Async(copy_region),
            CmdFlags::SELECTION_VARIANT,
            None,
        ),
        (
            "edit.kill_line",
            "Kill the rest of the line (through its break when only blanks are left), or N lines.",
            Handler::Sync(kill_line),
            kills,
            None,
        ),
        (
            "edit.kill_whole_line",
            "Kill the whole line with its break (N lines; negative: upward; 0: the text only).",
            Handler::Sync(kill_whole_line),
            kills,
            None,
        ),
        (
            "edit.kill_line_above",
            "Kill the line above the cursor's, with its break.",
            Handler::Sync(kill_line_above),
            kills,
            None,
        ),
        (
            "edit.kill_region_or_line",
            "Kill the region when it is active, else the rest of the line.",
            Handler::Async(kill_region_or_line),
            kills,
            None,
        ),
        (
            "edit.kill_word",
            "Kill to the end of the Nth word (backward for a negative count).",
            Handler::Sync(kill_word),
            kills,
            None,
        ),
        (
            "edit.kill_word_backward",
            "Kill to the start of the Nth word back (forward for a negative count).",
            Handler::Sync(kill_word_backward),
            kills,
            None,
        ),
        (
            "edit.yank",
            "Insert the newest kill (or the clipboard's new text) at every cursor; it replaces a region.",
            Handler::Async(yank),
            yanks,
            Some(DelSel::Yank),
        ),
        (
            "clipboard.paste",
            "Paste the clipboard text or newest kill at each cursor, replacing active regions, or send it \
             to the running program in a terminal.",
            Handler::Async(paste),
            CmdFlags::empty(),
            Some(DelSel::Yank),
        ),
    ];
    for (name, doc, handler, flags, delsel) in commands {
        let def = CommandDef::anywhere(name, doc, handler).with_flags(flags);
        reg.command(per_selection(CommandDef { delsel, ..def }))?;
    }
    Ok(())
}
