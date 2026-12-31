// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Check repeat counts before allocating because allocation failure aborts the editor.

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ColumnUnit, Pos};
use ned_core::command::{
    ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, DelSel, Handler, Invocation, StaticPlace,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::edit::EditError;
pub(crate) use ned_core::edit::repeat::{cursors, fits, repeated, replacement, times};
use ned_core::editor::Editor;
use ned_core::option::{INDENT_TABS, TAB_WIDTH, opt};
use ned_core::prompt::keys::{ascii_of, char_of};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::{SelCx, run_each};
use ned_display::Key;
use ned_lang::syntax::columns::next_tab_stop;
use ned_text::{Eol, Text};

use crate::delete::blanks_before;
use crate::motion::{per_selection, text_of};

/// Check all the spaces an edit needs before building any of its lines.
pub(crate) fn check_padding(spaces: impl Iterator<Item = usize>) -> CmdResult {
    fits(1, spaces.fold(0, usize::saturating_add), 1)
}

pub(crate) fn line_break(ed: &Editor, b: BufferId) -> &'static str {
    ed.buffers
        .get(b)
        .map_or(Eol::Lf, |b| b.form().text_eol())
        .line_break()
}

fn self_insert(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let Some(ArgValue::Text(text)) = args.get(0) else {
        return Err(CmdError::user("edit.self_insert runs from a printable key"));
    };
    insert_times(cx, inv, text)
}

fn insert_times(cx: &mut Cx<'_>, inv: &Invocation, text: &str) -> CmdResult {
    let Some(text) = ned_core::edit::repeat::typed(cx, inv, text)? else {
        return Ok(());
    };
    run_each(cx, inv, |s| s.insert(&text).map_err(edit_error))
}

/// Errors reach `Messages`, so never name a key from a secret prompt.
pub(crate) fn literal_char(key: Key, secret: bool) -> Result<char, CmdError> {
    char_of(ascii_of(key)).ok_or_else(|| {
        CmdError::user(if secret {
            "The key is no character".to_owned()
        } else {
            format!("{key} is no character")
        })
    })
}

pub(crate) fn remember_char(core: &AsyncCx, inv: &Invocation, c: char) -> CmdResult {
    let resolved = Args(std::iter::once(ArgValue::Char(c)).collect());
    core.update(|cx| ned_core::command::dispatch::resolved_args(cx.editor(), inv, resolved))?;
    Ok(())
}

fn insert_next_key(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let c = if let Some(ArgValue::Char(c)) = args.get(0) {
            *c
        } else {
            // The prompt can be gone once the key is read. Never store its secret in repeat history.
            let secret = core.read(|r| prompt::buffer::in_secret(r.editor(), &inv))?;
            let key = prompt::read_key(&core, Asker::of(&inv), "Insert key: ").await?;
            let c = literal_char(key, secret)?;
            if !secret {
                remember_char(&core, &inv, c)?;
            }
            c
        };
        core.update(|cx| {
            crate::stale::check_view(cx.editor(), &inv)?;
            insert_times(cx, &inv, c.encode_utf8(&mut [0; 4]))
        })?
    })
}

fn newline(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = times(inv.prefix.numeric())?;
    let eol = line_break(cx.editor(), inv.buffer);
    let breaks = replacement(cx, inv, eol, n)?;
    run_each(cx, inv, |s| s.insert(&breaks).map_err(edit_error))
}

fn open_line(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let n = times(inv.prefix.numeric())?;
    let breaks = repeated(line_break(cx.editor(), inv.buffer), n, cursors(cx, inv))?;
    run_each(cx, inv, |s| {
        let head = s.selection().head;
        s.insert(&breaks).map_err(edit_error)?;
        s.set_head(head);
        Ok(())
    })
}

fn column(text: &Text, p: Pos, tab: u32) -> u32 {
    text.to_line_col(p, ColumnUnit::Display { tab }).1
}

fn indent_text(from: u32, to: u32, tab: u32, tabs: bool) -> String {
    let mut out = String::new();
    let mut at = from;
    while tabs && at < to && next_tab_stop(at, tab) <= to {
        out.push('\t');
        at = next_tab_stop(at, tab);
    }
    out.extend(std::iter::repeat_n(' ', to.saturating_sub(at) as usize));
    out
}

fn tab_to_tab_stop(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let tab = opt(ed, TAB_WIDTH, inv.buffer, inv.view);
    let tabs = opt(ed, INDENT_TABS, inv.buffer, inv.view);
    run_each(cx, inv, |s| to_tab_stop(s, tab, tabs))
}

pub(crate) fn to_tab_stop(s: &mut SelCx<'_, '_>, tab: u32, tabs: bool) -> CmdResult {
    let head = s.selection().head;
    let (from, indent) = {
        let Some(text) = text_of(s) else {
            return Ok(());
        };
        let stop = next_tab_stop(column(&text, head, tab), tab);
        let from = blanks_before(&text, head);
        (from, indent_text(column(&text, from, tab), stop, tab, tabs))
    };
    s.replace(from..head, &indent).map_err(edit_error)?;
    s.set_head(from + indent.len());
    Ok(())
}

pub(crate) fn edit_error(err: EditError) -> CmdError {
    CmdError::user(err.to_string())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let writes = CmdFlags::REQUIRES_WRITABLE;
    reg.command(per_selection(CommandDef {
        delsel: Some(DelSel::Replace),
        ..CommandDef::at(
            StaticPlace::Internal,
            "edit.self_insert",
            "Insert the typed character at every cursor, as many times as the count says; it replaces an \
             active region.",
            Handler::Sync(self_insert),
        )
        // The dispatcher groups up to 21 consecutive inserts for undo. A count above one breaks the run.
        .with_flags(CmdFlags::AMALGAMATE | writes)
    }))?;
    reg.command(per_selection(CommandDef {
        delsel: Some(DelSel::Replace),
        ..CommandDef::anywhere(
            "edit.insert_next_key",
            "Insert the next key you type as it is at every cursor, whatever it is bound to: a real tab, an \
             escape (also Control-[) or another control character. It works in files and prompts and \
             replaces an active region; `\\<question>\\[prompt.abort]` cancels.",
            Handler::Async(insert_next_key),
        )
        .with_flags(writes)
    }))?;
    reg.command(per_selection(CommandDef {
        delsel: Some(DelSel::Replace),
        ..CommandDef::anywhere(
            "edit.newline",
            "Insert N line breaks at every cursor; they replace an active region.",
            Handler::Sync(newline),
        )
        .with_flags(writes)
    }))?;
    reg.command(per_selection(
        CommandDef::anywhere(
            "edit.open_line",
            "Insert a line break at every cursor, leaving point before it.",
            Handler::Sync(open_line),
        )
        .with_flags(writes),
    ))?;
    reg.command(per_selection(
        CommandDef::anywhere(
            "edit.tab_to_tab_stop",
            "Replace the blanks before every cursor with whitespace up to the next tab stop.",
            Handler::Sync(tab_to_tab_stop),
        )
        .with_flags(writes),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_core::edit::MAX_REPEATED;

    use super::*;

    #[test]
    fn padding_counts_all_lines_without_wrapping() {
        assert!(check_padding([MAX_REPEATED - 1, 1].into_iter()).is_ok());
        assert!(check_padding([MAX_REPEATED, 1].into_iter()).is_err());
        assert!(check_padding([usize::MAX, 1].into_iter()).is_err());
    }
}
