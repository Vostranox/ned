// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use super::*;

pub(super) fn refresh(cx: &mut Cx<'_>) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(mode_lines) = ed.ext.get::<ModeLines>().filter(|m| !m.lua.is_empty()) else {
        return;
    };
    let views = windows(ed);
    let timers: Vec<(Arc<str>, Duration)> = mode_lines
        .lua
        .iter()
        .filter(|(_, s)| s.timer.is_none() && !s.disabled)
        .filter_map(|(name, s)| Some((Arc::clone(name), s.every?)))
        .collect();
    for (name, period) in timers {
        let timer = ed
            .timers
            .add(now + period, Some(period), stale_marker(Arc::clone(&name)));
        if let Some(segment) = state(ed).lua.get_mut(&name) {
            segment.timer = Some(timer);
        }
    }
    let mut due = Vec::new();
    for (name, segment) in &mut state(ed).lua {
        segment.outputs.retain(|view, _| views.contains(view));
        let missing = views.iter().any(|v| !segment.outputs.contains_key(v));
        if !segment.disabled && (segment.stale || missing) {
            segment.stale = false;
            due.push((Arc::clone(name), Rc::clone(&segment.render)));
        }
    }
    if due.is_empty() {
        return;
    }
    let run = Rc::new(SegmentRun {
        due,
        views,
        results: RefCell::default(),
        interrupted: Cell::new(None),
    });
    let finish = Rc::clone(&run);
    cx.defer(ScriptCall {
        cb: run,
        args: Vec::new(),
        then: Some(Box::new(move |cx, result| finish.finish(cx, result))),
    });
}

pub(super) type Rendered = (Arc<str>, ViewId, Result<Value, ScriptError>);

/// One computation of the Lua segments that are due, deferred until the borrow is released.
pub(super) struct SegmentRun {
    pub(super) due: Vec<(Arc<str>, Rc<dyn ScriptFn>)>,
    pub(super) views: Vec<ViewId>,
    pub(super) results: RefCell<Vec<Rendered>>,
    /// The index in `due` of the interrupted segment.
    pub(super) interrupted: Cell<Option<usize>>,
}

impl ScriptFn for SegmentRun {
    /// A shared borrow keeps segment callbacks read-only.
    fn call(&self, core: &AsyncCx, _args: Vec<Value>) -> Result<Value, ScriptError> {
        for (i, (name, render)) in self.due.iter().enumerate() {
            for view in &self.views {
                let args = vec![Value::Handle(Handle::View(*view))];
                let result = core.read(|_| render.call(core, args)).unwrap_or_else(|err| {
                    Err(ScriptError::Reentrant {
                        origin: SourceLoc::of(err.at),
                    })
                });
                if let Err(err @ ScriptError::Interrupted(_)) = result {
                    self.interrupted.set(Some(i));
                    return Err(err);
                }
                self.results.borrow_mut().push((Arc::clone(name), *view, result));
            }
        }
        Ok(Value::Nil)
    }

    fn start(&self, _core: &AsyncCx, _args: Vec<Value>, _cancel: CancelToken) -> ScriptTask {
        let origin = self.origin();
        Box::pin(async move { Err(ScriptError::AsyncOutsideTask { origin }) })
    }

    fn origin(&self) -> SourceLoc {
        self.due.first().map_or_else(
            || SourceLoc {
                file: Arc::from("mode line"),
                line: 0,
            },
            |(_, render)| render.origin(),
        )
    }
}

impl SegmentRun {
    pub(super) fn finish(&self, cx: &mut Cx<'_>, result: Result<Value, ScriptError>) {
        let ed = cx.editor();
        let rendered: Vec<_> = self
            .results
            .take()
            .into_iter()
            .map(|(name, view, rendered)| (name, view, rendered.map(|value| spans_of_value(ed, &value))))
            .collect();
        let settled = state(ed).record(rendered);
        for report in settled.reports {
            ed.message(report);
        }
        for timer in settled.timers {
            ed.timers.cancel(timer);
        }
        for sub in settled.subs {
            ed.reg.subscriptions.remove(sub);
        }
        match (result, self.interrupted.get()) {
            (Err(_), Some(interrupted)) => self.quit_at(ed, interrupted),
            (Err(err), None) => ed.report_error("mode line", &CmdError::from(err)),
            (Ok(_), _) => {}
        }
    }

    /// Retry later segments next batch. The interrupted one keeps its previous output
    /// for unfinished windows until a dependency changes.
    pub(super) fn quit_at(&self, ed: &mut Editor, interrupted: usize) {
        let lua = &mut state(ed).lua;
        if let Some(segment) = self.due.get(interrupted).and_then(|(name, _)| lua.get_mut(name)) {
            // Cache empty output for unreached windows to prevent an immediate retry.
            for view in &self.views {
                segment.outputs.entry(*view).or_default();
            }
        }
        for (name, _) in self.due.iter().skip(interrupted + 1) {
            if let Some(segment) = lua.get_mut(name) {
                segment.stale = true;
            }
        }
        ed.report_error("mode line", &CmdError::Quit);
    }
}

pub(super) type RenderedSpans = (Arc<str>, ViewId, Result<Vec<Span>, ScriptError>);

#[derive(Debug, Default)]
pub(super) struct Settled {
    pub(super) reports: Vec<String>,
    pub(super) timers: Vec<TimerId>,
    pub(super) subs: Vec<SubId>,
}

impl ModeLines {
    /// Count at most one failure per segment per run, regardless of window count.
    /// Report the first failure in a row and disable the segment at [`MAX_FAILURES`].
    pub(super) fn record(&mut self, rendered: Vec<RenderedSpans>) -> Settled {
        let mut failed: BTreeMap<Arc<str>, Option<ScriptError>> = BTreeMap::new();
        for (name, view, spans) in rendered {
            let Some(segment) = self.lua.get_mut(&name) else {
                continue;
            };
            let first = failed.entry(name).or_default();
            match spans {
                Ok(spans) => {
                    segment.outputs.insert(view, spans);
                }
                Err(err) => {
                    segment.outputs.insert(view, Vec::new());
                    first.get_or_insert(err);
                }
            }
        }
        let mut settled = Settled::default();
        for (name, failure) in failed {
            let Some(segment) = self.lua.get_mut(&name) else {
                continue;
            };
            let Some(err) = failure else {
                segment.failures = 0;
                continue;
            };
            segment.failures += 1;
            if segment.failures == 1 {
                settled
                    .reports
                    .push(format!("[ned][error] mode-line segment {name}: {err}"));
            }
            if segment.failures >= MAX_FAILURES && !segment.disabled {
                segment.disabled = true;
                settled.reports.push(format!(
                    "[ned][error] mode-line segment {name} failed {} times in a row; disabled",
                    segment.failures
                ));
                settled.timers.extend(segment.timer.take());
                settled.subs.append(&mut segment.subs);
            }
        }
        settled
    }
}

/// Lua lists can mix strings and `{text, face}` pairs. Unknown faces inherit the bar's style.
pub(super) fn spans_of_value(ed: &Editor, value: &Value) -> Vec<Span> {
    let span = |item: &Value| -> Option<Span> {
        match item {
            Value::Str(text) => Some(Span::new(text.to_string(), &[])),
            Value::List(pair) => {
                let text = pair.first()?.as_str()?;
                let face = pair
                    .get(1)
                    .and_then(Value::as_str)
                    .and_then(|f| ed.reg.faces.id(f));
                Some(Span::new(text, face.as_slice()))
            }
            Value::Map(fields) => {
                let text = fields.get("text")?.as_str()?;
                let face = fields
                    .get("face")
                    .and_then(Value::as_str)
                    .and_then(|f| ed.reg.faces.id(f));
                Some(Span::new(text, face.as_slice()))
            }
            Value::Int(_) | Value::Num(_) => Some(Span::new(format!("{item:?}"), &[])),
            _ => None,
        }
    };
    match value {
        Value::List(items) => items.iter().filter_map(span).collect(),
        Value::Nil | Value::Bool(false) => Vec::new(),
        other => span(other).into_iter().collect(),
    }
}
