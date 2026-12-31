// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use super::*;

pub(super) fn expand(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        settled(&core).await?;
        if core.update(collapse)?? {
            return Ok(());
        }
        let spec = core.update(list_spec)??;
        core.update(suspend)?.ok_or_else(not_searching)?;
        let frame = inv.frame;
        let answer = ask_then(&core, &inv, &spec, Some(LIST_MAP), |cx| expand_into(cx, frame)).await;
        core.update(|cx| listed(cx, answer))?
    })
}

/// The search ring already keeps the history.
pub(super) fn list_spec(cx: &mut Cx<'_>) -> Result<ArgSpec, CmdError> {
    let frame = current(cx)?;
    let s = session(cx.editor()).ok_or_else(not_searching)?;
    if !s.top().others.cursors.is_empty() {
        return Err(CmdError::user("A search from several cursors does not expand"));
    }
    Ok(ArgSpec::Text {
        prompt: Arc::from(prompt_label(&frame, s.opoint, None)),
        history: Some(Arc::from(prompt::history::NONE)),
        initial: Initial::Text(Arc::from(frame.query.text.as_str())),
    })
}

pub(super) fn expand_into(cx: &mut Cx<'_>, frame: FrameId) {
    let ed = cx.editor();
    let Some(prompt) = prompt::buffer::innermost(ed, frame) else {
        return;
    };
    let (Some(input), Some(searched)) = (
        ed.prompts.get(prompt).map(|p| p.buffer),
        session(ed).map(|s| s.buffer),
    ) else {
        return;
    };
    let owner = unit(ed);
    let subs = [
        watch(ed, owner, input, list_input_changed),
        watch(ed, owner, searched, list_buffer_changed),
    ];
    if let Some(s) = session(ed) {
        s.expanded = Some(Expanded { prompt, input, subs });
    }
    show(cx);
}

pub(super) fn unit(ed: &mut Editor) -> UnitId {
    if let Some(unit) = searches(ed).unit {
        return unit;
    }
    let unit = ed.units.open("isearch's list");
    searches(ed).unit = Some(unit);
    unit
}

pub(super) fn watch(ed: &mut Editor, owner: UnitId, buffer: BufferId, changed: fn(&mut Cx<'_>)) -> SubId {
    ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::BufferChanged,
        priority: 0,
        scope: Scope::Buffer(buffer),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
            changed(cx);
            Ok(Value::Nil)
        })),
        owner,
    })
}

/// A list command may already have closed the prompt. If it never opened, resume the search.
pub(super) fn listed(cx: &mut Cx<'_>, answer: Result<ArgValue, CmdError>) -> CmdResult {
    let Some(s) = session(cx.editor()) else {
        return Ok(());
    };
    if s.expanded.is_none() {
        if s.suspended {
            resume(cx)?;
            show(cx);
        }
        return answer.map(drop);
    }
    drop_list(cx);
    match answer {
        Err(CmdError::Quit) => {
            end(cx, End::Cancel);
            Err(CmdError::Quit)
        }
        _ => {
            end(cx, End::Done);
            Ok(())
        }
    }
}

/// Taking `expanded` first lets the waiting [`expand`] command see that the list has closed.
pub(super) fn drop_list(cx: &mut Cx<'_>) {
    let Some(expanded) = session(cx.editor()).and_then(|s| s.expanded.take()) else {
        return;
    };
    let ed = cx.editor();
    for sub in expanded.subs {
        ed.reg.subscriptions.remove(sub);
    }
    say_after(ed, expanded.input, "");
    cx.emit(list_event(), None, vec![list_closed(expanded.prompt)]);
    if let Some(input) = prompt::buffer::input(cx.editor(), expanded.prompt) {
        prompt::buffer::accept(cx, expanded.prompt, ArgValue::Text(Arc::from(input)));
    }
}

pub(super) fn collapse(cx: &mut Cx<'_>) -> Result<bool, CmdError> {
    if session(cx.editor()).is_none_or(|s| s.expanded.is_none()) {
        return Ok(false);
    }
    drop_list(cx);
    resume(cx)?;
    show(cx);
    Ok(true)
}

/// A miss wraps because the list covers the whole range.
pub(super) fn list_input_changed(cx: &mut Cx<'_>) {
    let prompt = session(cx.editor()).and_then(|s| s.expanded.as_ref().map(|e| e.prompt));
    let Some(input) = prompt.and_then(|p| prompt::buffer::input(cx.editor(), p)) else {
        return;
    };
    let Some(old) = session(cx.editor()).map(|s| s.top().query.text.clone()) else {
        return;
    };
    // Updating the label also changes the prompt buffer. Keep the pending search running.
    if old == input {
        return;
    }
    let key = Instant::now();
    let searched = match input.strip_prefix(old.as_str()) {
        Some(more) => add(cx, more, key, false, true),
        None => current(cx).map(|frame| restart(cx, &frame, input, key, true)),
    };
    if searched.is_ok() {
        show(cx);
    }
}

pub(super) fn list_buffer_changed(cx: &mut Cx<'_>) {
    follow_edits(cx);
    display(cx, false);
}

pub(super) fn list_event() -> EventKind {
    EventKind::Feature(Arc::from(LIST_EVENT))
}

pub(super) fn list_closed(prompt: PromptId) -> Value {
    let mut table = BTreeMap::new();
    table.insert(Arc::from("prompt"), Value::Handle(Handle::Prompt(prompt)));
    table.insert(Arc::from("open"), Value::Bool(false));
    Value::Map(Rc::new(table))
}

pub(super) fn publish(cx: &mut Cx<'_>) {
    let Some(s) = session(cx.editor()) else {
        return;
    };
    let Some(prompt) = s.expanded.as_ref().map(|e| e.prompt) else {
        return;
    };
    let top = s.top();
    let position = |p: Pos| Value::Int(i64::try_from(p).unwrap_or(i64::MAX));
    let fields = [
        ("prompt", Value::Handle(Handle::Prompt(prompt))),
        ("window", Value::Handle(Handle::View(s.view))),
        ("string", Value::Str(Arc::from(top.query.text.as_str()))),
        ("regexp", Value::Bool(top.query.regexp)),
        ("case", Value::Str(Arc::from(top.query.case.name()))),
        ("lax", Value::Bool(top.query.lax)),
        ("syntax", Value::Str(Arc::from(syntax_name(top.query.syntax)))),
        (
            "bound",
            s.bound.as_ref().map_or(Value::Nil, |b| {
                Value::List(Rc::from([position(b.start), position(b.end)]))
            }),
        ),
        ("at", top.last_match_start().map_or(Value::Nil, position)),
        ("open", Value::Bool(true)),
    ];
    let table: BTreeMap<Arc<str>, Value> = fields.into_iter().map(|(k, v)| (Arc::from(k), v)).collect();
    let buffer = s.buffer;
    cx.emit(list_event(), Some(buffer), vec![Value::Map(Rc::new(table))]);
}

pub(super) fn next_line(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(line_step(core, true))
}

pub(super) fn previous_line(
    core: AsyncCx,
    _inv: Invocation,
    _args: Args,
) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(line_step(core, false))
}

/// A backward step finds the previous line's last match, then searches forward for its first.
/// Wait for each search so the next starts where it landed.
pub(super) async fn line_step(core: AsyncCx, forward: bool) -> CmdResult {
    settled(&core).await?;
    let Some(step) = core.update(|cx| line_search(cx, forward))?? else {
        return Ok(());
    };
    settled(&core).await?;
    if !forward {
        core.update(|cx| {
            if session(cx.editor()).is_some_and(|s| s.history.len() == step.depth) {
                row_start_search(cx, step.key);
            }
        })?;
        settled(&core).await?;
    }
    core.update(|cx| line_landed(cx, &step, forward))?
}

pub(super) struct LineStep {
    pub(super) was_forward: bool,
    pub(super) depth: usize,
    pub(super) key: Instant,
}

pub(super) fn line_search(cx: &mut Cx<'_>, forward: bool) -> Result<Option<LineStep>, CmdError> {
    let key = Instant::now();
    let prev = current(cx)?;
    if prev.query.text.is_empty() {
        return Ok(None);
    }
    let text = search_text(cx.editor()).ok_or_else(not_searching)?;
    let line = text.line_of(prev.last_match_start().unwrap_or(prev.point));
    let mut frame = prev.clone();
    frame.barrier = prev.point;
    frame.forward = forward;
    frame.found = Found::Yes;
    push(cx, frame);
    let from = text.line_range(if forward { line + 1 } else { line }).start;
    let limit = session(cx.editor())
        .and_then(|s| s.bound.as_ref().map(|b| b.end))
        .unwrap_or(text.len());
    if forward && (text.line_of(from) == line || from > limit) {
        if let Some(s) = session(cx.editor()) {
            s.top_mut().found = Found::No;
        }
    } else {
        search(cx, from, key);
    }
    let depth = session(cx.editor()).map_or(0, |s| s.history.len());
    Ok(Some(LineStep {
        was_forward: prev.forward,
        depth,
        key,
    }))
}

pub(super) fn row_start_search(cx: &mut Cx<'_>, key: Instant) {
    let Some(text) = search_text(cx.editor()) else {
        return;
    };
    let Some(s) = session(cx.editor()) else {
        return;
    };
    let Some(m) = s.top().matched() else {
        return;
    };
    s.top_mut().forward = true;
    search(cx, text.line_range(text.line_of(m.start)).start, key);
}

/// A quit while waiting already dropped the step's frame.
pub(super) fn line_landed(cx: &mut Cx<'_>, step: &LineStep, forward: bool) -> CmdResult {
    let s = session(cx.editor()).ok_or_else(not_searching)?;
    if s.history.len() != step.depth {
        return Ok(());
    }
    if s.top().found == Found::No {
        s.pop();
        s.note = Some(if forward {
            "no later line matches"
        } else {
            "no earlier line matches"
        });
    } else {
        turn(s.top_mut(), step.was_forward);
    }
    show(cx);
    Ok(())
}

pub(super) fn turn(frame: &mut Frame, forward: bool) {
    frame.forward = forward;
    if let Some(m) = frame.matched() {
        (frame.point, frame.other_end) = if forward {
            (m.end, Some(m.start))
        } else {
            (m.start, Some(m.end))
        };
    }
}
