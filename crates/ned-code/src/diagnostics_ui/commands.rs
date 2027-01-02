// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ColumnUnit, Pos};
use ned_complete::preview::TargetPreview;
use ned_complete::session::{Choice, SearchPlace, SessionSpec, SortOrder, pick};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::{Candidate, Category};
use ned_core::command::args::{ArgSpec, ArgValue, Args};
use ned_core::command::invocation::Prefix;
use ned_core::diagnostics::{Diagnostic, RequestCheck, map};
use ned_core::event::kinds::EventKind;
use ned_core::kill;
use ned_core::list::{FileRef, LocPos, Target};
use ned_core::prompt::Asker;
use ned_core::prompt::echo::flash;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Handler, Invocation};
use ned_text::Selection;

use super::annotate::{summary, summary_message};
use super::list;

pub const CHECK: &str = "diagnostics.check_requested";

fn candidate(b: BufferId, text: &ned_text::Text, d: &Diagnostic) -> Candidate {
    let (line, col) = text.to_line_col(d.range.start, ColumnUnit::Char);
    Candidate::new(format!("{}:{}  {}", line + 1, col + 1, summary_message(d)))
        .with_annotation(format!("{} ({})", d.severity.name(), d.source))
        .with_target(Target::Location {
            file: FileRef::Buffer(b),
            at: LocPos::Byte(d.range.start),
            end: Some(LocPos::Byte(d.range.end)),
        })
}

fn pick_command(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (name, candidates) = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let (name, text) = ed
                .buffers
                .get(inv.buffer)
                .map(|b| (Arc::clone(b.name()), b.text().clone()))
                .unwrap_or_default();
            let candidates = map::current(ed)
                .of(inv.buffer)
                .iter()
                .map(|d| candidate(inv.buffer, &text, d))
                .collect::<Vec<_>>();
            (name, candidates)
        })?;
        if candidates.is_empty() {
            return Err(CmdError::user("No diagnostics in this buffer"));
        }
        let source = Rc::new(StaticSource::new("diagnostics", Category::Location, candidates));
        let spec = SessionSpec {
            require_match: true,
            sort: SortOrder::Store,
            preview: Some(Rc::new(TargetPreview)),
            // An export's header names the buffer.
            place: Some(SearchPlace::Buffer(name)),
            ..SessionSpec::new("Diagnostic: ", source)
        };
        match pick(&core, Asker::of(&inv), spec).await? {
            Choice::Candidate(Candidate {
                target: Some(target), ..
            }) => crate::definitions::jump(&core, &inv, &target).await,
            _ => Ok(()),
        }
    })
}

fn list_command(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { list::show(&core, &inv).await })
}

/// Count each position once, even if several diagnostics start there. `diags` must be sorted.
fn step(diags: &[Diagnostic], at: Pos, n: i64) -> Option<Pos> {
    if n >= 0 {
        let mut i = diags.partition_point(|d| d.range.start <= at);
        for _ in 1..n.max(1) {
            let start = diags.get(i)?.range.start;
            i += diags[i..].partition_point(|d| d.range.start == start);
        }
        diags.get(i).map(|d| d.range.start)
    } else {
        let mut before = diags.partition_point(|d| d.range.start < at);
        let mut found = None;
        for _ in 0..n.unsigned_abs() {
            let start = diags[..before].last()?.range.start;
            before = diags[..before].partition_point(|d| d.range.start < start);
            found = Some(start);
        }
        found
    }
}

fn walk(cx: &mut Cx<'_>, inv: &Invocation, reset: bool, n: i64) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let snapshot = map::current(ed);
    let view = ed
        .views
        .get_mut(inv.view)
        .filter(|v| v.buffer == inv.buffer)
        .ok_or_else(|| CmdError::user("The window no longer shows the buffer with diagnostics"))?;
    let diags = snapshot.of(inv.buffer);
    let to = if reset {
        diags.first().map(|d| d.range.start)
    } else {
        step(diags, view.sels.primary().head, n)
    }
    .ok_or_else(|| {
        CmdError::user(if n < 0 {
            "No more diagnostics before point"
        } else {
            "No more diagnostics"
        })
    })?;
    let primary = view.sels.primary_index();
    view.sels.set(primary, Selection::at(to));
    if let Some((text, _)) = messages_at_point(cx, inv) {
        flash(cx.editor(), inv.frame, &text);
    }
    Ok(())
}

fn count(args: &Args) -> i64 {
    match args.0.first() {
        Some(ArgValue::Number(n)) => *n,
        _ => 1,
    }
}

fn next(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    if matches!(inv.prefix, Prefix::Universal(_)) {
        walk(cx, inv, true, 1)
    } else {
        walk(cx, inv, false, count(args))
    }
}

fn previous(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    walk(cx, inv, false, count(args).saturating_neg())
}

fn check(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let b = inv.buffer;
    if crate::attach::server_for(cx.editor(), b).is_some() {
        ned_core::edit::commit::commit_current(cx);
        crate::attach::flush(cx.editor(), b);
    }
    let request = EventKind::Feature(Arc::from(CHECK));
    cx.emit(request.clone(), Some(b), Vec::new());
    // A push server owns the check even when there is nothing to pull.
    if super::pull(cx, b) || cx.editor().diagnostics.claimed(b).is_some() {
        return Ok(());
    }
    let enabled = super::enabled(cx.editor());
    let checker = cx.editor().ext.get::<RequestCheck>().copied();
    if (enabled && checker.is_some_and(|run| (run.0)(cx, b)))
        || ned_core::event::bus::has_subscribers(cx.editor(), request, Some(b))
    {
        return Ok(());
    }
    Err(CmdError::user(if enabled {
        "No language server or checker serves this buffer"
    } else {
        "lsp.diagnostics is off"
    }))
}

fn clear(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    map::clear(cx, inv.buffer);
    Ok(())
}

fn messages_at_point(cx: &mut Cx<'_>, inv: &Invocation) -> Option<(String, String)> {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let view = ed.views.get(inv.view).filter(|v| v.buffer == inv.buffer)?;
    let at = view.sels.primary().head;
    let snapshot = map::current(ed);
    let text = ed.buffers.get(inv.buffer)?.text();
    let here = super::echo::at_point(text, snapshot.of(inv.buffer), at);
    (!here.is_empty()).then(|| {
        let original = here.iter().map(|d| &*d.message).collect::<Vec<_>>().join("\n");
        let display = here.into_iter().map(summary).collect::<Vec<_>>().join("\n");
        (display, original)
    })
}

fn show_at_point(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let (text, _) = messages_at_point(cx, inv).ok_or_else(|| CmdError::user("No diagnostic at point"))?;
    flash(cx.editor(), inv.frame, &text);
    Ok(())
}

fn copy(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let (text, original) =
        messages_at_point(cx, inv).ok_or_else(|| CmdError::user("No diagnostic at point"))?;
    kill::kill_new(cx, kill::KillEntry::text(original));
    cx.editor().message(text);
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "lsp.diagnostics_pick",
        "Pick a diagnostic of this buffer, previewing each, and go to it.",
        Handler::Async(pick_command),
    ))?;
    reg.command(CommandDef::anywhere(
        "lsp.diagnostics_list",
        "List diagnostics for open files in this project, or for this buffer outside a project.",
        Handler::Async(list_command),
    ))?;
    for (name, doc, run) in [
        (
            "lsp.diagnostics_next",
            "Go to the next diagnostic of this buffer; with a count, that many on; with \\[prefix.universal], the first one.",
            next as fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult,
        ),
        (
            "lsp.diagnostics_previous",
            "Go to the previous diagnostic of this buffer; with a count, that many back.",
            previous,
        ),
    ] {
        reg.command(CommandDef::anywhere(name, doc, Handler::Sync(run)).with_args([ArgSpec::PrefixNum]))?;
    }
    for (name, doc, run) in [
        (
            "lsp.diagnostics_check",
            "Check this buffer now with its language server, or its command checker if no server handles diagnostics.",
            check as fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult,
        ),
        (
            "lsp.diagnostics_clear",
            "Forget the diagnostics of this buffer until its next check.",
            clear,
        ),
        (
            "lsp.diagnostics_at_point",
            "Show the diagnostics at point in the echo area.",
            show_at_point,
        ),
        (
            "lsp.diagnostics_copy",
            "Copy the messages of the diagnostics at point to the kill ring.",
            copy,
        ),
    ] {
        reg.command(CommandDef::anywhere(name, doc, Handler::Sync(run)))?;
    }
    Ok(())
}
