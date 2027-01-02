// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Line and column navigation with a live preview.

use std::cell::Cell;
use std::convert::Infallible;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{self, Either, LocalBoxFuture};
use ned_base::{BufferId, ColumnUnit, FrameId, Pos, SubId, UnitId, ViewId};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Initial, Invocation,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::FaceSpec;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Value};
use ned_core::view::history::SavedPlace;
use ned_layout::{LineNumbers, NumberMode};
use ned_text::{DecorKind, DecorScope, Decoration, Gravity, Text};

use crate::isearch::{mark_start, place};

/// The prompt history shared with `jump.line` when it reads a line number.
const HISTORY: &str = "goto-line";

const PROMPT: &str = "Go to line: ";

const NOT_A_NUMBER: &str = "Enter a number.";

pub const PREVIEW_FACE: &str = "goto-preview-line";

const NAMESPACE: &str = "goto-preview";

/// `N`, `N:` or `N:C` gives a one-based line and a zero-based character column.
pub fn parse(input: &str) -> Option<(u32, u32)> {
    let (line, col) = match input.split_once(':') {
        Some((line, col)) => (line, col),
        None => (input, ""),
    };
    if line.is_empty()
        || !line.bytes().all(|b| b.is_ascii_digit())
        || !col.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let number = |s: &str| {
        if s.is_empty() {
            Some(0)
        } else {
            s.parse::<u32>().ok()
        }
    };
    Some((number(line)?, number(col)?))
}

/// Line zero means the first line. Lines past the end give the end of the text.
pub fn position(text: &Text, line: u32, col: u32) -> Pos {
    let index = line.saturating_sub(1);
    if index >= text.line_count() {
        return text.len();
    }
    text.from_line_col(index, col, ColumnUnit::Char)
}

fn goto_line(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if inv.prefix.is_given() {
            let line = u32::try_from(inv.prefix.numeric().max(1)).unwrap_or(u32::MAX);
            return core.update(|cx| jump(cx.editor(), &inv, line, 0))?;
        }
        let origin = core
            .update(|cx| SavedPlace::capture(cx.editor(), inv.view))?
            .ok_or_else(|| CmdError::user(ned_core::view::WINDOW_CLOSED))?;
        let kept = core.update(|cx| show_numbers(cx.editor(), inv.view, Some(ABSOLUTE)))?;
        // Restore the window's numbers before propagating a prompt error or cancellation.
        let asked = ask_until_a_position(&core, &inv, Rc::new(origin)).await;
        core.update(|cx| show_numbers(cx.editor(), inv.view, kept))?;
        asked
    })
}

const ABSOLUTE: LineNumbers = LineNumbers {
    mode: NumberMode::Absolute,
    ..LineNumbers::RELATIVE
};

/// Return the previous override. `None` uses the buffer's setting.
pub(crate) fn show_numbers(
    ed: &mut Editor,
    view: ViewId,
    numbers: Option<LineNumbers>,
) -> Option<LineNumbers> {
    let v = ed.views.get_mut(view)?;
    std::mem::replace(&mut v.numbers, numbers)
}

async fn ask_until_a_position(core: &AsyncCx, inv: &Invocation, origin: Rc<SavedPlace>) -> CmdResult {
    loop {
        let answer = ask_previewing(core, inv, origin.clone()).await;
        let restored = core.update(|cx| {
            let ed = cx.editor();
            crate::stale::check_view(ed, inv)?;
            origin.restore(ed, inv.view).map_err(CmdError::from)
        })?;
        let typed = answer?;
        restored?;
        if let Some((line, col)) = parse(&typed) {
            return core.update(|cx| jump(cx.editor(), inv, line, col))?;
        }
        if !typed.is_empty() {
            core.update(|cx| cx.editor().message(NOT_A_NUMBER))?;
        }
    }
}

fn jump(ed: &mut Editor, inv: &Invocation, line: u32, col: u32) -> CmdResult {
    crate::stale::check_view(ed, inv)?;
    let (buffer, view) = (inv.buffer, inv.view);
    ed.flush(buffer);
    let text = ed
        .buffers
        .get(buffer)
        .map(|b| b.text())
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let at = position(text, line, col);
    let from = ed.views[view].sels.primary().head;
    mark_start(ed, view, buffer, from);
    place(ed, view, at);
    ned_core::view::view::recenter(ed, view);
    Ok(())
}

async fn ask_previewing(
    core: &AsyncCx,
    inv: &Invocation,
    origin: Rc<SavedPlace>,
) -> Result<String, CmdError> {
    let spec = ArgSpec::Text {
        prompt: Arc::from(PROMPT),
        history: Some(Arc::from(HISTORY)),
        initial: Initial::Empty,
    };
    let asking = std::pin::pin!(prompt::ask(core, Asker::of(inv), &spec, None));
    // `select` polls the prompt first: its first poll opens it, so the watcher finds it on its own.
    let watching_id = Cell::new(None);
    let highlight = Rc::new(Cell::new(None));
    let watching = std::pin::pin!(async {
        // Keep the prompt usable even if the preview can't subscribe.
        watching_id.set(
            core.update(|cx| watch(cx, inv.frame, inv.view, origin, highlight.clone()))
                .ok()
                .flatten(),
        );
        future::pending::<Infallible>().await
    });
    let answer = match future::select(asking, watching).await {
        Either::Left((answer, _)) => answer,
        Either::Right((never, _)) => match never {},
    };
    core.update(|cx| {
        let ed = cx.editor();
        if let Some(sub) = watching_id.get() {
            ed.reg.subscriptions.remove(sub);
        }
        clear_highlight(ed, inv.buffer, &highlight);
    })?;
    match answer? {
        ArgValue::Text(text) => Ok(text.to_string()),
        _ => Err(CmdError::user("No text was read")),
    }
}

#[derive(Default)]
struct Previews {
    unit: Option<UnitId>,
}

type Highlight = Cell<Option<ned_base::DecorId>>;

fn watch(
    cx: &mut Cx<'_>,
    frame: FrameId,
    view: ViewId,
    origin: Rc<SavedPlace>,
    highlight: Rc<Highlight>,
) -> Option<SubId> {
    let ed = cx.editor();
    let prompt = prompt::buffer::innermost(ed, frame)?;
    let buffer = ed.prompts.get(prompt)?.buffer;
    let unit = match ed.ext.get::<Previews>().and_then(|p| p.unit) {
        Some(unit) => unit,
        None => {
            let unit = ed.units.open("goto preview");
            ed.ext.get_or_default::<Previews>().unit = Some(unit);
            unit
        }
    };
    let preview = move |cx: &mut Cx<'_>, _: &[Value]| {
        let ed = cx.editor();
        let typed = prompt::buffer::input(ed, prompt).unwrap_or_default();
        // An empty or invalid answer also replaces the previous preview.
        let buffer = origin.buffer;
        clear_highlight(ed, buffer, &highlight);
        if ed.views.get(view).is_some_and(|v| v.buffer == buffer)
            && origin.restore(ed, view).is_ok()
            && let Some((line, col)) = parse(&typed)
            && let Some(text) = ed.buffers.get(buffer).map(|b| b.text().clone())
        {
            let at = position(&text, line, col);
            place(ed, view, at);
            highlight_line(ed, view, buffer, text.line_range(text.line_of(at)), &highlight);
            ned_core::view::view::recenter(ed, view);
        }
        Ok(Value::Nil)
    };
    let sub = ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::BufferChanged,
        priority: 0,
        scope: Scope::Buffer(buffer),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(preview)),
        owner: unit,
    });
    Some(sub)
}

fn highlight_line(
    ed: &mut Editor,
    view: ViewId,
    buffer: BufferId,
    line: std::ops::Range<Pos>,
    highlight: &Highlight,
) {
    let (Some(ns), Some(face)) = (ed.reg.namespaces.id(NAMESPACE), ed.reg.faces.id(PREVIEW_FACE)) else {
        return;
    };
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let decoration = Decoration {
        range: line,
        kind: DecorKind::Highlight { face },
        priority: 100,
        scope: DecorScope::View(view),
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: false,
        data: None,
    };
    highlight.set(Some(b.derived().decor.add(ns, decoration)));
}

fn clear_highlight(ed: &mut Editor, buffer: BufferId, highlight: &Highlight) {
    if let Some(id) = highlight.take()
        && let Some(ns) = ed.reg.namespaces.id(NAMESPACE)
    {
        ed.flush(buffer);
        if let Some(b) = ed.buffers.get_mut(buffer) {
            b.derived().decor.remove(ns, id);
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let region = reg.editor().reg.faces.id("region");
    reg.face(
        PREVIEW_FACE,
        FaceSpec {
            inherit: region.into_iter().collect(),
            ..FaceSpec::default()
        },
    );
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    reg.command(
        CommandDef::anywhere(
            "goto.line",
            "Go to a line, or a line and column (N:C), with point following the input; a prefix argument \
             is the line.",
            Handler::Async(goto_line),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    Ok(())
}
