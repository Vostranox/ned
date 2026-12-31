// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! With one cursor, paging can land on inline comparison rows that have no buffer position.
//! In directory buffers, `settled` keeps page motions on entry names in the special state.

use ned_base::Pos;
use ned_core::command::{Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::Cx;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::term::CopyMotion;
use ned_core::view::rows as cursor_rows;
use ned_core::view::view::with_layout;
use ned_layout::RecenterAt;

use crate::motion::{BEGINNING, END, Landing, move_heads, numeric, page_size, per_selection, settled};

fn set_primary_head(cx: &mut Cx<'_>, inv: &Invocation, to: Pos) {
    if let Some(v) = cx.editor().views.get_mut(inv.view) {
        let i = v.sels.primary_index();
        let s = *v.sels.primary();
        v.sels.set(i, ned_text::Selection { head: to, ..s });
    }
}

fn page(cx: &mut Cx<'_>, inv: &Invocation, down: bool) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let Some(view) = ed.views.get(inv.view) else {
        return Ok(());
    };
    let head = view.sels.primary().head;
    let rows = numeric(inv.prefix).map(|n| if down { n } else { n.saturating_neg() });
    let motion = CopyMotion::Page {
        rows: rows.unwrap_or_else(|| page_size(&view.layout) * if down { 1 } else { -1 }),
        counted: rows.is_some(),
    };
    if let Some(full) = motion.apply(ed, inv.view) {
        return if full {
            Ok(())
        } else {
            Err(CmdError::user(if down { END } else { BEGINNING }))
        };
    }
    let landing = with_layout(ed, inv.view, |layout, doc| match rows {
        Some(rows) => {
            layout.scroll(doc, rows);
            let edge = layout.keep_shown(doc, head, Some(ned_text::Goal::Column(0)));
            (edge.map_or(head, |(to, _)| to), false)
        }
        None => {
            let page = layout.scroll_page(doc, head, down);
            (page.pos, page.at_edge)
        }
    });
    let Some((to, at_edge)) = landing else {
        return Ok(());
    };
    if at_edge {
        return Err(CmdError::user(if down { END } else { BEGINNING }));
    }
    if rows.is_none() && cursor_rows::paged(cx.editor(), inv.view, down, to != head) {
        return Ok(());
    }
    set_primary_head(cx, inv, to);
    Ok(())
}

fn page_down(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    settled(cx, inv, inv.prefix.numeric() >= 0, |cx| page(cx, inv, true))
}

fn page_up(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    settled(cx, inv, inv.prefix.numeric() < 0, |cx| page(cx, inv, false))
}

fn half_page(cx: &mut Cx<'_>, inv: &Invocation, down: bool) -> CmdResult {
    if (CopyMotion::HalfPage { down })
        .apply(cx.editor(), inv.view)
        .is_some()
    {
        return Ok(());
    }
    if cursor_rows::half_page(cx.editor(), inv.view, down) {
        return Ok(());
    }
    move_heads(cx, inv, |m, s| {
        if m.primary {
            return Landing::At(m.layout.half_page(m.doc, s.head, down));
        }
        Landing::At(m.layout.half_page_target(m.doc, s.head, down))
    })
}

fn half_page_down(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    settled(cx, inv, true, |cx| half_page(cx, inv, true))
}

fn half_page_up(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    settled(cx, inv, false, |cx| half_page(cx, inv, false))
}

/// A count resets the cycle so the next call starts in the middle.
#[derive(Clone, Copy, Debug)]
struct RecenterStep(usize);

fn recenter_target(last: Option<usize>, repeated: bool, count: Option<i64>) -> (RecenterAt, Option<usize>) {
    const CYCLE: [RecenterAt; 3] = [RecenterAt::Middle, RecenterAt::Top, RecenterAt::Bottom];
    if let Some(n) = count {
        return (
            RecenterAt::Row(i32::try_from(n.clamp(-10_000, 10_000)).unwrap_or(0)),
            None,
        );
    }
    let step = match last {
        Some(last) if repeated => (last + 1) % CYCLE.len(),
        _ => 0,
    };
    (CYCLE[step], Some(step))
}

fn recenter_cycle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let repeated = inv.last == Some(inv.command);
    let last = ed.ext.get::<RecenterStep>().map(|step| step.0);
    let (at, step) = recenter_target(last, repeated, numeric(inv.prefix));
    if let Some(step) = step {
        ed.ext.insert(RecenterStep(step));
    } else {
        ed.ext.remove::<RecenterStep>();
    }
    ed.flush(inv.buffer);
    if CopyMotion::Recenter(at).apply(ed, inv.view).is_some() {
        return Ok(());
    }
    let Some(head) = ed.views.get(inv.view).map(|v| v.sels.primary().head) else {
        return Ok(());
    };
    with_layout(ed, inv.view, |layout, doc| layout.recenter(doc, head, at, 0));
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [crate::SyncCommand; 5] = [
        (
            "view.page_down",
            "Scroll the window a screen down (N rows with a count), the cursor staying in view.",
            page_down,
        ),
        (
            "view.page_up",
            "Scroll the window a screen up (N rows with a count), the cursor staying in view.",
            page_up,
        ),
        (
            "view.half_page_down",
            "Move every cursor half a window of lines down, to the line start, and recentre.",
            half_page_down,
        ),
        (
            "view.half_page_up",
            "Move every cursor half a window of lines up, to the line start, and recentre.",
            half_page_up,
        ),
        (
            "view.recenter_cycle",
            "Put the cursor's line in the middle of the window, then at its top, then at its bottom.",
            recenter_cycle,
        ),
    ];
    for (name, doc, handler) in commands {
        let def =
            CommandDef::anywhere(name, doc, Handler::Sync(handler)).with_flags(CmdFlags::KEEP_SELECTION);
        reg.command(per_selection(def))?;
    }
    Ok(())
}
