// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Inlay hints for visible lines. Hidden buffers defer refresh until shown again.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BufferId, CancelToken, FaceId, Pos, Prio, SubId, TimerId, UnitId, Version, ViewId};
use ned_core::event::{EventKind, Scope};
use ned_core::face::{ColorRef, FaceSpec};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, Callback, CmdError, Cx, Editor, TaskScope, Value, decor};
use ned_lsp::lsp_types::{self, InlayHint, InlayHintLabel};
use ned_lsp::{PositionEncoding, ServerHandle};
use ned_text::{CursorRel, DecorKind, DecorScope, Decoration, Gravity, Side, StyledText, Text};
use rustc_hash::FxHashMap;

use crate::attach;
use crate::util::{event_buffer, lines_covered, provider_enabled, subscription, visible_lines};

pub const NAMESPACE: &str = "lsp-inlay-hints";

pub const FACE: &str = "inlay-hint";

/// Over the syntax faces, under the searches' highlights.
const PRIORITY: i32 = 150;

pub const SCROLL_DEBOUNCE: Duration = Duration::from_millis(75);

ned_core::declare_options! {
    /// Whether a buffer whose language server offers inlay hints shows them: the types the server infers
    /// (`let x: i32`) and the parameter names of a call's arguments (`add(a: 1, b: 2)`), as dim chips
    /// inside the line, for the lines on screen. They are not in the buffer: the cursor steps over them,
    /// and copying or saving never includes them. They follow edits 0.5 s after the last change. Off by
    /// default; turning it on or off takes effect at once. `init.lua`: `ned.opt.lsp.inlay_hints = true`; in
    /// `settings.toml`: `inlay_hints = true` under `[lsp]`.
    pub ENABLE: bool = "lsp.inlay_hints", default false, scopes GLOBAL, flags PERSIST, apply apply_enable;
}

#[derive(Default)]
struct Hints {
    buffers: FxHashMap<BufferId, Tracked>,
    unit: UnitId,
}

#[derive(Default)]
struct Tracked {
    /// An empty list triggers an immediate refresh when a hidden buffer comes back into view.
    asked: Vec<Range<u32>>,
    pending: Option<CancelToken>,
    generation: Option<u64>,
    sub: Option<SubId>,
    scroll: Option<TimerId>,
}

fn hints(ed: &mut Editor) -> &mut Hints {
    ed.ext.get_or_default::<Hints>()
}

fn enabled(ed: &Editor) -> bool {
    opt(ed, ENABLE, BufferId::default(), ViewId::default())
}

fn track(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if attach::server_for(ed, b).is_none() {
        return;
    }
    let unit = hints(ed).unit;
    let has_sub = hints(ed).buffers.get(&b).is_some_and(|t| t.sub.is_some());
    if !has_sub {
        let sub = subscription(unit, Scope::Buffer(b), EventKind::ViewVisibleRange, on_scrolled);
        let sub = ed.subscribe(sub);
        hints(ed).buffers.entry(b).or_default().sub = Some(sub);
    }
    refresh(cx, b);
}

fn untrack(ed: &mut Editor, b: BufferId) {
    let Some(tracked) = hints(ed).buffers.remove(&b) else {
        return;
    };
    if let Some(pending) = tracked.pending {
        pending.cancel();
    }
    if let Some(sub) = tracked.sub {
        ed.reg.subscriptions.remove(sub);
    }
    if let Some(timer) = tracked.scroll {
        ed.timers.cancel(timer);
    }
    clear(ed, b);
}

fn clear(ed: &mut Editor, b: BufferId) {
    let Some(ns) = ed.reg.namespaces.id(NAMESPACE) else {
        return;
    };
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.derived().decor.replace(ns, None, Vec::new());
    }
}

pub(crate) fn refresh(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if !enabled(ed) {
        return;
    }
    let lines = visible_lines(ed, b);
    let cancel = CancelToken::detached();
    let Some(tracked) = hints(ed).buffers.get_mut(&b) else {
        return;
    };
    if let Some(timer) = tracked.scroll.take() {
        ed.timers.cancel(timer);
    }
    let Some(tracked) = hints(ed).buffers.get_mut(&b) else {
        return;
    };
    tracked.generation = None;
    if lines.is_empty() {
        tracked.asked.clear();
        if let Some(previous) = tracked.pending.take() {
            previous.cancel();
        }
        return;
    }
    if let Some(previous) = tracked.pending.replace(cancel.clone()) {
        previous.cancel();
    }
    tracked.asked.clone_from(&lines);
    cx.spawn(TaskScope::Detached, "lsp.inlay_hints", move |core| {
        Box::pin(async move {
            let Ok(prepared) = attach::prepare(&core, b, &cancel).await else {
                failed(&core, b, &cancel);
                return;
            };
            // In the same turn of the core as the preparation: no server event comes in between.
            let _ = core.update(|cx| asked_on(cx, b, &cancel, &prepared));
            let offered = prepared
                .server
                .capabilities()
                .is_some_and(|caps| provider_enabled(caps.inlay_hint_provider.as_ref()));
            if !offered {
                let _ =
                    core.update(|cx| finish(cx.editor(), b, &cancel, prepared.synced.version, Vec::new()));
                return;
            }
            let mut found: Vec<InlayHint> = Vec::new();
            for shown in &lines {
                let text = &prepared.synced.text;
                let last = shown.end.min(text.line_count()).max(shown.start + 1) - 1;
                let span = text.line_range(shown.start).start..text.line_range(last).end;
                let params = lsp_types::InlayHintParams {
                    text_document: prepared.document(),
                    range: prepared.range(span),
                    work_done_progress_params: Default::default(),
                };
                match prepared
                    .server
                    .request::<lsp_types::request::InlayHintRequest>(params, &cancel)
                    .await
                {
                    Ok(hints) => found.extend(hints.unwrap_or_default()),
                    Err(_) => {
                        failed(&core, b, &cancel);
                        return;
                    }
                }
            }
            let Ok(Some(face)) = core.read(|r| r.editor().reg.faces.id(FACE)) else {
                return;
            };
            let (text, encoding) = (prepared.synced.text.clone(), prepared.encoding);
            let made = core
                .services()
                .cpu
                .run(Prio::Interactive, cancel.clone(), move |_| {
                    decorations(&text, encoding, &found, face)
                })
                .await;
            if let Ok(made) = made {
                let _ = core.update(|cx| finish(cx.editor(), b, &cancel, prepared.synced.version, made));
            } else {
                failed(&core, b, &cancel);
            }
        })
    });
}

/// No provider counts as an empty answer so the requested lines stay covered.
fn finish(ed: &mut Editor, b: BufferId, cancel: &CancelToken, version: Version, made: Vec<Decoration>) {
    if let Some(tracked) = hints(ed).buffers.get_mut(&b)
        && tracked.pending.as_ref().is_some_and(|c| c.same(cancel))
    {
        tracked.pending = None;
        show(ed, b, version, made);
    }
}

/// Forget the failed request's lines so the next view change can retry.
fn failed(core: &AsyncCx, b: BufferId, cancel: &CancelToken) {
    let _ = core.update(|cx| {
        if let Some(tracked) = hints(cx.editor()).buffers.get_mut(&b)
            && tracked.pending.as_ref().is_some_and(|c| c.same(cancel))
        {
            tracked.pending = None;
            tracked.asked.clear();
            tracked.generation = None;
        }
    });
}

/// Only count requests made after the document opened on this connection.
/// Otherwise the start event must retry after reopening it.
fn asked_on(cx: &mut Cx<'_>, b: BufferId, cancel: &CancelToken, prepared: &attach::Prepared) {
    let Some(generation) = prepared.opened_on() else {
        return;
    };
    if let Some(tracked) = hints(cx.editor()).buffers.get_mut(&b)
        && tracked.pending.as_ref().is_some_and(|c| c.same(cancel))
    {
        tracked.generation = Some(generation);
    }
}

/// Keep the current hints if the change log no longer reaches `version`.
fn show(ed: &mut Editor, b: BufferId, version: Version, mut made: Vec<Decoration>) {
    let ns = decor::namespace(ed, NAMESPACE);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if buffer.version() != version {
        let Some(changes) = buffer.changes().since(version) else {
            return;
        };
        for d in &mut made {
            let assoc = match d.gravity.0 {
                Gravity::Left => ned_text::Assoc::Before,
                Gravity::Right => ned_text::Assoc::After,
            };
            let at = changes.map(d.range.start, assoc);
            d.range = at..at;
        }
    }
    buffer.derived().decor.replace(ns, None, made);
}

pub fn shown(ed: &Editor, b: BufferId) -> Vec<(Pos, String)> {
    let (Some(ns), Some(buffer)) = (ed.reg.namespaces.id(NAMESPACE), ed.buffers.get(b)) else {
        return Vec::new();
    };
    let filter = ned_text::DecorFilter {
        namespaces: Some(vec![ns]),
        ..ned_text::DecorFilter::default()
    };
    let len = buffer.text().len();
    let mut found: Vec<(Pos, String)> = buffer
        .decor()
        .query(0..len + 1, &filter)
        .filter_map(|(range, _, d)| match &d.kind {
            DecorKind::Inline { text, .. } => Some((range.start, text.text.to_string())),
            _ => None,
        })
        .collect();
    found.sort();
    found
}

fn label(hint: &InlayHint) -> String {
    let text = match &hint.label {
        InlayHintLabel::String(text) => text.clone(),
        InlayHintLabel::LabelParts(parts) => parts.iter().map(|p| p.value.as_str()).collect(),
    };
    text.replace(['\n', '\r'], " ")
}

/// Typed text goes after a parameter hint to join the argument, but before a type hint
/// so the hint follows the expression.
fn decorations(
    text: &Text,
    encoding: PositionEncoding,
    found: &[InlayHint],
    face: FaceId,
) -> Vec<Decoration> {
    found
        .iter()
        .filter_map(|hint| {
            let label = label(hint);
            if label.trim().is_empty() {
                return None;
            }
            let at = encoding.offset(text, hint.position).min(text.len());
            let left = if hint.padding_left == Some(true) { " " } else { "" };
            let right = if hint.padding_right == Some(true) { " " } else { "" };
            let start = u32::try_from(left.len()).unwrap_or(0);
            let end = start + u32::try_from(label.len()).unwrap_or(u32::MAX - start);
            let shown = format!("{left}{label}{right}");
            let (gravity, cursor) = if hint.kind == Some(lsp_types::InlayHintKind::PARAMETER) {
                (Gravity::Left, CursorRel::AfterText)
            } else {
                (Gravity::Right, CursorRel::BeforeText)
            };
            Some(Decoration {
                range: at..at,
                kind: DecorKind::Inline {
                    text: StyledText {
                        text: Arc::from(shown.as_str()),
                        faces: Arc::from([(start..end, face)]),
                    },
                    side: Side::After,
                    cursor,
                },
                priority: PRIORITY,
                scope: DecorScope::Buffer,
                gravity: (gravity, gravity),
                evaporate: false,
                data: None,
            })
        })
        .collect()
}

fn apply_enable(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if args.first().and_then(Value::as_bool).unwrap_or(false) {
        let buffers: Vec<BufferId> = cx.editor().buffers.iter().map(|(b, _)| b).collect();
        for b in buffers {
            track(cx, b);
        }
    } else {
        let ed = cx.editor();
        let tracked: Vec<BufferId> = hints(ed).buffers.keys().copied().collect();
        for b in tracked {
            untrack(ed, b);
        }
    }
    Ok(Value::Nil)
}

fn on_attached(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args)
        && enabled(cx.editor())
    {
        track(cx, b);
    }
    Ok(Value::Nil)
}

fn on_detached(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = event_buffer(args) {
        untrack(cx.editor(), b);
    }
    Ok(Value::Nil)
}

fn on_scrolled(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = event_buffer(args) else {
        return Ok(Value::Nil);
    };
    let due = cx.services().clock.now() + SCROLL_DEBOUNCE;
    let ed = cx.editor();
    let lines = visible_lines(ed, b);
    let Some(tracked) = hints(ed).buffers.get_mut(&b) else {
        return Ok(Value::Nil);
    };
    if lines_covered(&tracked.asked, &lines) {
        if let Some(timer) = tracked.scroll.take() {
            ed.timers.cancel(timer);
        }
        return Ok(Value::Nil);
    }
    if tracked.asked.is_empty() {
        refresh(cx, b);
        return Ok(Value::Nil);
    }
    if let Some(previous) = tracked.scroll.take() {
        ed.timers.cancel(previous);
    }
    let timer = ed.timers.add(
        due,
        None,
        Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
            if let Some(tracked) = hints(cx.editor()).buffers.get_mut(&b) {
                tracked.scroll = None;
            }
            refresh(cx, b);
            Ok(Value::Nil)
        })),
    );
    if let Some(tracked) = hints(ed).buffers.get_mut(&b) {
        tracked.scroll = Some(timer);
    }
    Ok(Value::Nil)
}

/// The server can be ready before its start event reaches the core.
pub(crate) fn server_started(cx: &mut Cx<'_>, server: &ServerHandle, generation: u64) {
    if !enabled(cx.editor()) {
        return;
    }
    for b in attach::buffers_of(cx.editor(), server) {
        let asked = hints(cx.editor())
            .buffers
            .get(&b)
            .is_some_and(|tracked| tracked.generation == Some(generation));
        if !asked {
            refresh(cx, b);
        }
    }
}

pub(crate) fn server_refreshed(cx: &mut Cx<'_>, server: &ServerHandle) {
    if !enabled(cx.editor()) {
        return;
    }
    for b in attach::buffers_of(cx.editor(), server) {
        refresh(cx, b);
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let palette = |name: &str| Some(ColorRef::Palette(Arc::from(name)));
    reg.face(
        FACE,
        FaceSpec {
            fg: palette("fg-dim"),
            bg: palette("bg-alt"),
            pill: Some(true),
            ..FaceSpec::default()
        },
    );
    decor::namespace(reg.editor(), NAMESPACE);
    let unit = reg.unit();
    reg.extension(Hints {
        unit,
        ..Hints::default()
    });
    attach::on_attachment(reg, on_attached, on_detached);
    Ok(())
}
