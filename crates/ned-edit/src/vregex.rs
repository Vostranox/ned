// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Live regexp feedback for isearch and query-replace.
//! Decorate only the searching window's visible ranges, falling back to lines near point.
//! Omit numbered previews when counting earlier matches would exceed the byte limit.

use std::cell::Cell;
use std::convert::Infallible;
use std::ops::Range;
use std::rc::Rc;

use futures_util::future::{self, Either};
use ned_base::{BufferId, FaceId, FrameId, Pos, SubId, UnitId, Version, ViewId};
use ned_core::command::{ArgSpec, ArgValue, CmdError, Invocation};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::palette_face;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_search::buffer::{Match, Searcher};
use ned_text::{CursorRel, DecorKind, DecorScope, Decoration, Gravity, Side, StyledText, Text};

use crate::replace::{Replacer, with_group_texts};

pub const GROUP_FACES: [&str; 2] = ["isearch-group-1", "isearch-group-2"];
pub const PREVIEW_FACE: &str = "replace-preview";
const ERROR_FACE: &str = "error";

pub const NAMESPACE: &str = "vregex";
const ERROR_NAMESPACE: &str = "vregex-error";

/// Above isearch's own highlights (the lazy matches at 200, the current one at 210).
const GROUP_PRIORITY: i32 = 220;

/// Query-replace prompts highlight matches at the priority of isearch's lazy matches.
const MATCH_PRIORITY: i32 = 200;

/// A pattern matching every character would otherwise create a decoration for each one.
const MOST_MATCHES: usize = 4096;

/// Keep the byte budget for `\#` in sync with isearch's Rust engine count limit.
const COUNT_BEFORE: usize = 64 << 10;

#[derive(Clone)]
pub(crate) struct Live {
    pub view: ViewId,
    pub searcher: Searcher,
    pub replacer: Option<Replacer>,
    pub bound: Option<Range<Pos>>,
    pub version: Version,
    /// The replacement count (`\#`) at the start of the bound or, without a bound, the buffer.
    pub first: usize,
    /// Query-replace needs match highlights here. Isearch draws its own.
    pub matches: bool,
}

#[derive(Default)]
struct Feedback {
    live: Option<Live>,
    buffer: Option<BufferId>,
    visible: Option<(SubId, BufferId)>,
    unit: Option<UnitId>,
}

struct Faces {
    groups: [FaceId; 2],
    preview: FaceId,
    lazy: FaceId,
}

impl Faces {
    fn of(ed: &Editor) -> Option<Faces> {
        let faces = &ed.reg.faces;
        Some(Faces {
            groups: [faces.id(GROUP_FACES[0])?, faces.id(GROUP_FACES[1])?],
            preview: faces.id(PREVIEW_FACE)?,
            lazy: faces.id(crate::isearch::LAZY_FACE)?,
        })
    }
}

fn unit(ed: &mut Editor) -> UnitId {
    if let Some(unit) = ed.ext.get::<Feedback>().and_then(|f| f.unit) {
        return unit;
    }
    let unit = ed.units.open("live regexp feedback");
    ed.ext.get_or_default::<Feedback>().unit = Some(unit);
    unit
}

pub(crate) fn show(ed: &mut Editor, live: Option<Live>) {
    clear_decorations(ed);
    let buffer = live.as_ref().and_then(|l| ed.views.get(l.view)).map(|v| v.buffer);
    let listening = ed.ext.get_or_default::<Feedback>().visible.map(|(_, b)| b);
    if listening != buffer {
        if let Some((sub, _)) = ed.ext.get_or_default::<Feedback>().visible.take() {
            ed.reg.subscriptions.remove(sub);
        }
        // Only the searching window's buffer listens, so other buffers' redisplays queue no event.
        if let Some(buffer) = buffer {
            let owner = unit(ed);
            let sub = ed.subscribe(Subscription {
                id: SubId::default(),
                kind: EventKind::ViewVisibleRange,
                priority: 0,
                scope: Scope::Buffer(buffer),
                once: false,
                is_async: false,
                callback: Callback::Rust(Rc::new(visible_changed)),
                owner,
            });
            ed.ext.get_or_default::<Feedback>().visible = Some((sub, buffer));
        }
    }
    let Some(live) = live else {
        ed.ext.get_or_default::<Feedback>().live = None;
        return;
    };
    ed.ext.get_or_default::<Feedback>().live = Some(live);
    refresh(ed);
}

fn showing(ed: &Editor, view: ViewId) -> bool {
    ed.ext
        .get::<Feedback>()
        .and_then(|f| f.live.as_ref())
        .is_some_and(|live| live.view == view)
}

/// `view.visible_range` passes the buffer first and the view second.
fn visible_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(Value::Handle(Handle::View(view))) = args.get(1)
        && showing(ed, *view)
    {
        refresh(ed);
    }
    Ok(Value::Nil)
}

fn refresh(ed: &mut Editor) {
    let Some(faces) = Faces::of(ed) else {
        return;
    };
    let Some(view) = ed
        .ext
        .get::<Feedback>()
        .and_then(|f| f.live.as_ref())
        .map(|l| l.view)
    else {
        return;
    };
    let Some(buffer) = ed.views.get(view).map(|v| v.buffer) else {
        return;
    };
    ed.flush(buffer);
    let Some(source) = ed.buffers.get(buffer) else {
        return;
    };
    let shown = ed
        .views
        .get(view)
        .map(|v| shown_parts(v, source.text()))
        .unwrap_or_default();
    let Some(live) = ed.ext.get::<Feedback>().and_then(|f| f.live.as_ref()) else {
        return;
    };
    let decorations = decorations(live, source, &shown, &faces);
    clear_decorations(ed);
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, decorations);
    }
    ed.ext.get_or_default::<Feedback>().buffer = Some(buffer);
}

/// Text may have changed since redisplay, invalidating the shown byte boundaries.
fn shown_parts(v: &ned_core::view::View, text: &Text) -> Vec<Range<Pos>> {
    let len = text.len();
    if v.shown.is_empty() {
        let line = text.line_of(v.sels.primary().head.min(len));
        let first = text.line_range(line.saturating_sub(64)).start;
        let last = text
            .line_range((line + 64).min(text.line_count().saturating_sub(1)))
            .end;
        let head = v.sels.primary().head.min(len);
        let start = text.floor_char_boundary(head.saturating_sub(COUNT_BEFORE / 2).max(first));
        let end = text.floor_char_boundary(head.saturating_add(COUNT_BEFORE / 2).min(last));
        let around = start..end.max(start);
        return vec![around];
    }
    v.shown
        .iter()
        .map(|r| text.floor_char_boundary(r.start.min(len))..text.floor_char_boundary(r.end.min(len)))
        .filter(|r| !r.is_empty())
        .collect()
}

fn decorations(
    live: &Live,
    source: &ned_core::Buffer,
    shown: &[Range<Pos>],
    faces: &Faces,
) -> Vec<Decoration> {
    let text = source.text();
    let mut bound = live.bound.clone();
    if let Some(range) = &mut bound {
        let Some(mapped) = crate::isearch::map_match_since(source, live.version, range) else {
            return Vec::new();
        };
        *range = mapped;
    }
    let replacing = live.matches || live.replacer.is_some();
    let allowed = |m: &Range<Pos>| !replacing || ned_core::list::editable::allows_range(source, m);
    let parts: Vec<Range<Pos>> = shown
        .iter()
        .filter_map(|part| match &bound {
            Some(bound) => {
                let (start, end) = (part.start.max(bound.start), part.end.min(bound.end));
                (start <= end).then(|| text.floor_char_boundary(start)..text.floor_char_boundary(end))
            }
            None => Some(part.clone()),
        })
        .collect();
    let numbered = live.replacer.as_ref().is_some_and(Replacer::counts);
    let mut from = bound.as_ref().map_or(0, |b| b.start);
    let mut budget = COUNT_BEFORE;
    let mut count = live.first;
    let mut last = None;
    let mut out = Vec::new();
    let mut painted = 0;
    for part in parts {
        if numbered && part.start > from {
            let gap = part.start - from;
            if gap > budget
                || live
                    .searcher
                    .for_each_within(text, from..part.start, |m| {
                        if m.start < part.start && allowed(&m) && crate::replace::counts_match(&m, &mut last)
                        {
                            count += 1;
                        }
                    })
                    .is_err()
            {
                return decorations(
                    &Live {
                        replacer: None,
                        ..live.clone()
                    },
                    source,
                    shown,
                    faces,
                );
            }
            budget -= gap;
        }
        from = part.end;
        let mut matches = Vec::new();
        let scanned = live.searcher.for_each_match_within(text, part.clone(), |m| {
            if !allowed(&m.range) || !crate::replace::counts_match(&m.range, &mut last) {
                return;
            }
            if !m.range.is_empty() && painted + matches.len() < MOST_MATCHES {
                matches.push((m, count));
            }
            count += 1;
        });
        if numbered && scanned.is_err() {
            return decorations(
                &Live {
                    replacer: None,
                    ..live.clone()
                },
                source,
                shown,
                faces,
            );
        }
        for (m, count) in matches {
            paint(live, text, &m, count, faces, &mut out);
            painted += 1;
        }
        if painted >= MOST_MATCHES {
            break;
        }
    }
    out
}

fn paint(live: &Live, text: &Text, m: &Match, count: usize, faces: &Faces, out: &mut Vec<Decoration>) {
    let Match { range, groups } = m;
    if live.matches {
        out.push(highlight(live.view, range.clone(), faces.lazy, MATCH_PRIORITY));
    }
    for (i, group) in groups.iter().enumerate().skip(1) {
        if let Some(g) = group.clone().filter(|g| !g.is_empty()) {
            let face = faces.groups[(i + 1) % 2];
            out.push(highlight(live.view, g, face, GROUP_PRIORITY));
        }
    }
    if let Some(replacer) = &live.replacer {
        let replacement = with_group_texts(text, range, groups, |matched, group| {
            replacer.replacement_of(matched, group, count, false)
        });
        out.push(Decoration {
            range: range.end..range.end,
            kind: DecorKind::Inline {
                text: StyledText::plain(&replacement, Some(faces.preview)),
                side: Side::Before,
                cursor: CursorRel::AfterText,
            },
            priority: GROUP_PRIORITY,
            scope: DecorScope::View(live.view),
            gravity: (Gravity::Left, Gravity::Left),
            evaporate: false,
            data: None,
        });
    }
}

fn highlight(view: ViewId, range: Range<Pos>, face: FaceId, priority: i32) -> Decoration {
    Decoration {
        range,
        kind: DecorKind::Highlight { face },
        priority,
        scope: DecorScope::View(view),
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn clear_decorations(ed: &mut Editor) {
    let Some(buffer) = ed.ext.get_or_default::<Feedback>().buffer.take() else {
        return;
    };
    let Some(ns) = ed.reg.namespaces.id(NAMESPACE) else {
        return;
    };
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, Vec::new());
    }
}

pub(crate) type Watcher = Rc<dyn Fn(&mut Editor, &str) -> Result<Option<Live>, String>>;

pub(crate) async fn ask_watched(
    core: &AsyncCx,
    inv: &Invocation,
    spec: &ArgSpec,
    watch: Watcher,
) -> Result<ArgValue, CmdError> {
    let asking = std::pin::pin!(prompt::ask(core, Asker::of(inv), spec, None));
    // `select` polls the prompt first: its first poll opens it, so the watcher finds it on its own.
    let frame = inv.frame;
    let subscribed = Cell::new(None);
    let subscribed = &subscribed;
    let watching = std::pin::pin!(async move {
        // A watcher that cannot subscribe leaves the prompt without feedback.
        let sub = core
            .update(|cx| watch_prompt(cx.editor(), frame, watch))
            .ok()
            .flatten();
        subscribed.set(sub);
        future::pending::<Infallible>().await
    });
    let answer = match future::select(asking, watching).await {
        Either::Left((answer, _)) => answer,
        Either::Right((never, _)) => match never {},
    };
    core.update(|cx| unwatch(cx.editor(), subscribed.get()))?;
    answer
}

/// Innermost prompt last.
#[derive(Default)]
struct Watched {
    prompts: Vec<WatchedPrompt>,
    said: Option<BufferId>,
}

struct WatchedPrompt {
    sub: SubId,
    run: Rc<dyn Fn(&mut Editor)>,
}

fn watch_prompt(ed: &mut Editor, frame: FrameId, watch: Watcher) -> Option<SubId> {
    let prompt = prompt::buffer::innermost(ed, frame)?;
    let buffer = ed.prompts.get(prompt)?.buffer;
    let owner = unit(ed);
    let run: Rc<dyn Fn(&mut Editor)> = Rc::new(move |ed: &mut Editor| {
        let typed = prompt::buffer::input(ed, prompt).unwrap_or_default();
        match watch(ed, &typed) {
            Ok(live) => {
                say_error(ed, buffer, None);
                show(ed, live);
            }
            Err(error) => {
                say_error(ed, buffer, Some(&error));
                show(ed, None);
            }
        }
    });
    let changed = Rc::clone(&run);
    let sub = ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::BufferChanged,
        priority: 0,
        scope: Scope::Buffer(buffer),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
            changed(cx.editor());
            Ok(Value::Nil)
        })),
        owner,
    });
    let watched = WatchedPrompt {
        sub,
        run: Rc::clone(&run),
    };
    ed.ext.get_or_default::<Watched>().prompts.push(watched);
    run(ed);
    Some(sub)
}

fn say_error(ed: &mut Editor, buffer: BufferId, error: Option<&str>) {
    let ns = ned_core::decor::namespace(ed, ERROR_NAMESPACE);
    let face = ed.reg.faces.id(ERROR_FACE);
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let end = b.text().len();
    let decorations: Vec<Decoration> = error
        .map(|error| Decoration {
            range: end..end,
            kind: DecorKind::Inline {
                text: StyledText::plain(&format!(" [{error}]"), face),
                side: Side::After,
                cursor: CursorRel::BeforeText,
            },
            priority: 0,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Right, Gravity::Right),
            evaporate: false,
            data: None,
        })
        .into_iter()
        .collect();
    let said = !decorations.is_empty();
    b.derived().decor.replace(ns, None, decorations);
    ed.ext.get_or_default::<Watched>().said = said.then_some(buffer);
}

/// Restore the outer prompt's feedback when a nested prompt closes.
fn unwatch(ed: &mut Editor, sub: Option<SubId>) {
    let watched = ed.ext.get_or_default::<Watched>();
    if let Some(sub) = sub {
        watched.prompts.retain(|p| p.sub != sub);
        ed.reg.subscriptions.remove(sub);
    }
    let outer = watched.prompts.last().map(|p| Rc::clone(&p.run));
    if let Some(buffer) = watched.said.take() {
        say_error(ed, buffer, None);
    }
    match outer {
        Some(run) => run(ed),
        None => show(ed, None),
    }
}

pub(crate) fn error_line(error: &impl std::fmt::Display) -> String {
    let message = error.to_string();
    let reason = message.lines().next_back().unwrap_or_default();
    reason.strip_prefix("error: ").unwrap_or(reason).to_owned()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.face(GROUP_FACES[0], palette_face(Some("bg"), Some("magenta")));
    reg.face(GROUP_FACES[1], palette_face(Some("bg"), Some("accent")));
    reg.face(PREVIEW_FACE, palette_face(Some("green"), Some("bg-green")));
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    ned_core::decor::namespace(reg.editor(), ERROR_NAMESPACE);
    Ok(())
}
