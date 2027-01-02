// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The narrowing prompt filters file names as you type and highlights each matching component.
//! Accepting an empty pattern clears the filter. Cancelling restores the previous pattern.
//! A watcher refresh preserves the filter and marks. A manual refresh clears the filter.
//! File operations act only on visible entries.
//! Draw matches separately so narrowing can reuse the surviving rows unchanged.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FaceId, Pos, SubId, UnitId, Version, ViewId};
use ned_core::command::{ArgSpec, ArgValue, Args, CmdResult, Initial, Invocation, StaticPlace};
use ned_core::decor::{HighlightSink, ViewCtx, ViewportDecorator};
use ned_core::edit::commit::BufferChange;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_core::{AsyncCx, CmdError, Cx};
use ned_match::{Highlight as Matched, Pattern};

use crate::buffer::{self, DirState, Faces, here, rerender, state, state_mut};
use crate::listing::Entry;

const NAMESPACE: &str = "dired-narrow";

/// The matches draw over the names' own faces.
const MATCH_PRIORITY: i32 = 100;

static EPOCH: AtomicU64 = AtomicU64::new(1);

pub(crate) struct NarrowIndex {
    /// The buffer's version once the render was in: the positions hold for that text only.
    pub(crate) version: Option<Version>,
    /// Changes with every narrowed render, so redisplay asks for the matches again.
    epoch: u64,
    pattern: Arc<Pattern>,
    /// Each shown name's start, its length in the text and its entry, in the order of the text.
    names: Vec<(Pos, usize, Arc<Entry>)>,
}

impl NarrowIndex {
    pub(crate) fn new(pattern: Arc<Pattern>, names: Vec<(Pos, usize, Arc<Entry>)>) -> Self {
        NarrowIndex {
            version: None,
            epoch: EPOCH.fetch_add(1, Ordering::Relaxed),
            pattern,
            names,
        }
    }
}

struct NarrowMatches {
    faces: [FaceId; 4],
    scratch: Vec<Matched>,
}

impl NarrowMatches {
    fn index<'a>(v: &'a ViewCtx<'_>) -> Option<&'a NarrowIndex> {
        v.buffer_ext
            .get::<DirState>()
            .and_then(|d| d.narrowed.as_ref())
            .filter(|index| index.version == Some(v.version))
    }
}

impl ViewportDecorator for NarrowMatches {
    fn decorate(&mut self, v: &ViewCtx<'_>, r: Range<Pos>, out: &mut HighlightSink) {
        let Some(index) = Self::index(v) else {
            return;
        };
        let first = index.names.partition_point(|(at, len, _)| at + len <= r.start);
        for (at, len, entry) in &index.names[first..] {
            if *at >= r.end {
                break;
            }
            // Replacing control characters with `?` can change byte offsets.
            if *len != entry.ls.name.len() {
                continue;
            }
            self.scratch.clear();
            index.pattern.highlight(&entry.ls.name, &mut self.scratch);
            for m in self.scratch.iter().filter(|m| m.range.end <= *len) {
                let face = self.faces[m.component % self.faces.len()];
                out.push(at + m.range.start..at + m.range.end, face, MATCH_PRIORITY);
            }
        }
    }

    fn epoch(&self, v: &ViewCtx<'_>) -> u64 {
        Self::index(v).map_or(0, |index| index.epoch)
    }
}

struct Narrowing {
    buf: BufferId,
    view: ViewId,
    sub: SubId,
}

struct Listeners(UnitId);

pub(crate) fn set_filter(cx: &mut Cx<'_>, buf: BufferId, input: &str) {
    let Some(d) = state_mut(cx.editor(), buf) else {
        return;
    };
    let filter = (!input.trim().is_empty()).then(|| Arc::from(input));
    if d.revealed.take().is_some() || d.filter != filter {
        d.filter = filter;
        rerender(cx, buf);
    }
}

fn begin(cx: &mut Cx<'_>, buf: BufferId, view: ViewId) {
    end(cx);
    let ed = cx.editor();
    let unit = match ed.ext.get::<Listeners>() {
        Some(listeners) => listeners.0,
        None => {
            let unit = ed.units.open("dir narrowing");
            ed.ext.insert(Listeners(unit));
            unit
        }
    };
    let sub = ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::BufferChanged,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(heard)),
        owner: unit,
    });
    ed.ext.insert(Narrowing { buf, view, sub });
}

fn end(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    if let Some(n) = ed.ext.remove::<Narrowing>() {
        ed.reg.subscriptions.remove(n.sub);
    }
}

fn heard(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let changed: Vec<BufferId> = args
        .iter()
        .filter_map(|arg| match arg {
            Value::Handle(Handle::Payload(p)) => p.downcast_ref::<BufferChange>().map(|c| c.buffer),
            _ => None,
        })
        .collect();
    let ed = cx.editor();
    let Some((buf, view)) = ed.ext.get::<Narrowing>().map(|n| (n.buf, n.view)) else {
        return Ok(Value::Nil);
    };
    let prompt = ed
        .prompts
        .iter()
        .find(|(_, p)| p.origin == view && changed.contains(&p.buffer))
        .map(|(id, _)| id);
    if let Some(id) = prompt {
        let input = ned_core::prompt::buffer::input(ed, id).unwrap_or_default();
        set_filter(cx, buf, &input);
    }
    Ok(Value::Nil)
}

fn narrow(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, before, revealed, spot) = core.update(|cx| {
            let (buf, at) = here(cx, &inv)?;
            let ed = cx.editor();
            let d = state(ed, buf).ok_or_else(buffer::not_listing)?;
            let (before, revealed) = (d.filter.clone(), d.revealed.clone());
            let spot =
                buffer::entry_at(ed, buf, at).map(|(_, tag)| buffer::Spot::Entry(tag.entry.key.clone()));
            begin(cx, buf, inv.view);
            Ok::<_, CmdError>((buf, before, revealed, spot))
        })??;
        let spec = ArgSpec::Text {
            prompt: Arc::from("Focus on files: "),
            history: Some(Arc::from("dired-narrow")),
            initial: before.clone().map_or(Initial::Empty, Initial::Text),
        };
        let answer = ask(&core, Asker::of(&inv), &spec, None).await;
        core.update(|cx| {
            end(cx);
            match &answer {
                Ok(ArgValue::Text(t)) => set_filter(cx, buf, t),
                _ => {
                    let Some(d) = state_mut(cx.editor(), buf) else {
                        return;
                    };
                    if d.filter != before || d.revealed != revealed {
                        d.filter = before;
                        d.revealed = revealed;
                        if let Some(spot) = spot {
                            buffer::place_after_render(cx.editor(), inv.view, buf, spot);
                        }
                        rerender(cx, buf);
                    } else if let Some(spot) = spot {
                        buffer::place_later(cx, inv.view, buf, spot);
                    }
                }
            }
        })?;
        answer.map(drop)
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let faces = reg
        .editor()
        .ext
        .get::<Faces>()
        .map(Faces::narrow)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the directory faces are not registered")))?;
    reg.decorator(
        NAMESPACE,
        Box::new(NarrowMatches {
            faces,
            scratch: Vec::new(),
        }),
    );
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[(
            "dir.narrow",
            "Filter the directory listing as you type. Submit empty input to clear the filter. \
             Hidden entries keep their marks, but file operations skip them.",
            narrow,
        )],
    )
}
