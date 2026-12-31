// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Semantic tokens refine the buffer's syntax captures. Only the wire result used for deltas belongs
//! to the connection. The last colours stay on screen while a replacement is in flight.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, Prio, SubId, TimerId};
use ned_core::event::kinds::EventKind;
use ned_core::option::opt;
use ned_core::syntax::semantic::{self, Token};
use ned_core::{AsyncCx, Callback, CmdError, Cx, Editor, TaskScope, Value};
use ned_lang::Face;
use ned_lsp::lsp_types::{
    SemanticTokensFullOptions, SemanticTokensLegend, SemanticTokensOptions, SemanticTokensServerCapabilities,
    ServerCapabilities,
};
use ned_lsp::semantic::Tokens;
use ned_lsp::{LspError, PositionEncoding, RawJson, ServerPhase};
use ned_text::Text;
use serde_json::json;

use crate::attach::{self, Prepared, SEMANTIC_TOKENS, attached_mut};
use crate::util::{event_buffer, lines_covered, merge_lines, visible_lines};

/// At this line count, prefer range requests over full documents when both are available.
const RANGE_LINES: u32 = 10_000;

#[derive(Default)]
pub(crate) struct Tracked {
    generation: u64,
    previous: Option<Arc<Tokens>>,
    pending: Option<CancelToken>,
    /// Wait for the document debounce, even when a foreground request flushed the batch early.
    dirty: bool,
    /// Includes a page on either side so small scrolls need no new request.
    asked: Vec<Range<u32>>,
    subscription: Option<SubId>,
    scroll: Option<TimerId>,
}

fn tracked(ed: &mut Editor, b: BufferId) -> Option<&mut Tracked> {
    attached_mut(ed, b)?.tokens.as_mut()
}

fn provider(caps: &ServerCapabilities) -> Option<&SemanticTokensOptions> {
    match caps.semantic_tokens_provider.as_ref()? {
        SemanticTokensServerCapabilities::SemanticTokensOptions(options) => Some(options),
        SemanticTokensServerCapabilities::SemanticTokensRegistrationOptions(registration) => {
            Some(&registration.semantic_tokens_options)
        }
    }
}

fn full(options: &SemanticTokensOptions) -> bool {
    !matches!(options.full, None | Some(SemanticTokensFullOptions::Bool(false)))
}

pub(crate) fn apply_enable(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    ned_lua::unit::apply_after_reload(cx, SEMANTIC_TOKENS.name, |cx| {
        for server in attach::servers(cx.editor()) {
            for b in attach::buffers_of(cx.editor(), &server) {
                start(cx, b);
            }
        }
    });
    Ok(Value::Nil)
}

/// Both opening a document on a running connection and the connection starting reach here.
pub(crate) fn start(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(server) = attach::server_for(ed, b) else {
        return;
    };
    let enabled = server
        .spec()
        .semantic_tokens
        .unwrap_or_else(|| opt(ed, SEMANTIC_TOKENS, b, Default::default()));
    let status = server.status();
    if enabled && status.phase != ServerPhase::Running {
        return;
    }
    let offered = enabled
        && server
            .capabilities()
            .is_some_and(|caps| provider(&caps).is_some_and(|p| p.range == Some(true) || full(p)));
    let Some(a) = attached_mut(ed, b) else { return };
    if !offered {
        let old = a.tokens.take();
        stop(ed, b, old);
        return;
    }
    if a.tokens
        .as_ref()
        .is_some_and(|t| t.generation == status.generation)
    {
        return;
    }
    if let Some(old) = a.tokens.replace(Tracked {
        generation: status.generation,
        ..Tracked::default()
    }) {
        cancel(ed, old);
    }
    refresh(cx, b);
}

fn cancel(ed: &mut Editor, old: Tracked) {
    if let Some(pending) = old.pending {
        pending.cancel();
    }
    if let Some(sub) = old.subscription {
        ed.reg.subscriptions.remove(sub);
    }
    if let Some(timer) = old.scroll {
        ed.timers.cancel(timer);
    }
}

pub(crate) fn stop(ed: &mut Editor, b: BufferId, old: Option<Tracked>) {
    if let Some(old) = old {
        cancel(ed, old);
        semantic::clear(ed, b);
    }
}

pub(crate) fn changed(ed: &mut Editor, b: BufferId) {
    if let Some(t) = tracked(ed, b) {
        t.dirty = true;
        if let Some(pending) = t.pending.take() {
            pending.cancel();
        }
        if let Some(timer) = t.scroll.take() {
            ed.timers.cancel(timer);
        }
    }
}

pub(crate) fn debounced(cx: &mut Cx<'_>, b: BufferId) {
    if let Some(t) = tracked(cx.editor(), b)
        && std::mem::take(&mut t.dirty)
    {
        refresh(cx, b);
    }
}

fn scrolled(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = event_buffer(args) else {
        return Ok(Value::Nil);
    };
    let due = cx.services().clock.now() + crate::inlay::SCROLL_DEBOUNCE;
    let ed = cx.editor();
    let lines = visible_lines(ed, b);
    let Some(t) = tracked(ed, b) else {
        return Ok(Value::Nil);
    };
    let skip = t.dirty || lines_covered(&t.asked, &lines);
    let first = t.asked.is_empty();
    if let Some(timer) = t.scroll.take() {
        ed.timers.cancel(timer);
    }
    if skip {
        return Ok(Value::Nil);
    }
    if first {
        refresh(cx, b);
    } else {
        let timer = ed.timers.add(
            due,
            None,
            Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
                refresh(cx, b);
                Ok(Value::Nil)
            })),
        );
        if let Some(t) = tracked(ed, b) {
            t.scroll = Some(timer);
        }
    }
    Ok(Value::Nil)
}

fn pages(ed: &Editor, b: BufferId, count: u32) -> Vec<Range<u32>> {
    let mut lines = visible_lines(ed, b);
    for line in &mut lines {
        let page = line.end - line.start;
        line.start = line.start.saturating_sub(page);
        line.end = line.end.saturating_add(page).min(count);
    }
    lines.retain(|line| !line.is_empty());
    merge_lines(&mut lines);
    lines
}

pub(crate) fn refresh(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(t) = tracked(ed, b).filter(|t| !t.dirty) else {
        return;
    };
    let generation = t.generation;
    if let Some(timer) = t.scroll.take() {
        ed.timers.cancel(timer);
    }
    let Some(doc) = attach::prepared_now(ed, b) else {
        return;
    };
    if doc.opened_on() != Some(generation) {
        return;
    }
    let Some(caps) = doc.server.capabilities() else {
        return;
    };
    let Some(options) = provider(&caps) else { return };
    let count = doc.synced.text.line_count();
    let ranged = options.range == Some(true) && (!full(options) || count >= RANGE_LINES);
    let lines = if ranged { pages(ed, b, count) } else { Vec::new() };
    let Some(t) = tracked(ed, b) else { return };
    if let Some(pending) = t.pending.take() {
        pending.cancel();
    }
    t.asked.clone_from(&lines);
    if ranged && t.subscription.is_none() {
        let sub = attach::subscribe(ed, b, EventKind::ViewVisibleRange, scrolled);
        if let Some(t) = tracked(ed, b) {
            t.subscription = Some(sub);
        }
    } else if !ranged && let Some(sub) = t.subscription.take() {
        ed.reg.subscriptions.remove(sub);
    }
    if ranged && lines.is_empty() {
        return;
    }
    let Some(t) = tracked(ed, b) else { return };
    let cancel = CancelToken::detached();
    t.pending = Some(cancel.clone());
    let delta = !ranged
        && matches!(
            options.full,
            Some(SemanticTokensFullOptions::Delta { delta: Some(true) })
        );
    let previous = t.previous.clone().filter(|_| delta);
    cx.spawn(TaskScope::Detached, "lsp.semantic_tokens", move |core| {
        Box::pin(async move {
            let result = request(&core, &doc, lines, previous, &cancel).await;
            let _ = core.update(|cx| {
                let ed = cx.editor();
                let Some(t) = tracked(ed, b) else { return };
                if !t.pending.as_ref().is_some_and(|c| c.same(&cancel)) {
                    return;
                }
                t.pending = None;
                if doc.opened_on() != Some(generation) {
                    return;
                }
                if let Some(result) = result {
                    t.previous = result.base.filter(|_| delta);
                    semantic::set(ed, b, doc.synced.version, result.spans);
                } else {
                    t.asked.clear();
                    t.previous = None;
                }
            });
        })
    });
}

/// Range replies never become delta bases.
#[derive(Default)]
struct ResultSet {
    spans: Vec<Token>,
    base: Option<Arc<Tokens>>,
}

async fn ask(
    doc: &Prepared,
    method: &str,
    params: serde_json::Value,
    cancel: &CancelToken,
) -> Result<RawJson, LspError> {
    let params = RawJson::encode(&params).map_err(|error| LspError::Encode(error.to_string()))?;
    doc.server.request_raw(method, Some(params), cancel).await
}

/// Decode all ranges together off the core, since a range provider may return the entire file.
async fn request(
    core: &AsyncCx,
    doc: &Prepared,
    lines: Vec<Range<u32>>,
    previous: Option<Arc<Tokens>>,
    cancel: &CancelToken,
) -> Option<ResultSet> {
    if !lines.is_empty() {
        let mut replies = Vec::new();
        for shown in lines {
            let range =
                doc.synced.text.line_range(shown.start).start..doc.synced.text.line_range(shown.end).start;
            let params = json!({"textDocument": doc.document(), "range": doc.range(range.clone())});
            let raw = ask(doc, "textDocument/semanticTokens/range", params, cancel)
                .await
                .ok()?;
            replies.push((Some(range), raw));
        }
        return decode(core, doc, replies, None, cancel).await;
    }
    // A server may forget a result id. A rejected or invalid delta needs a fresh base.
    if let Some(id) = previous.as_ref().and_then(|tokens| tokens.result_id.as_ref()) {
        let params = json!({"textDocument": doc.document(), "previousResultId": id});
        match ask(doc, "textDocument/semanticTokens/full/delta", params, cancel).await {
            Ok(raw) => {
                if let Some(result) = decode(core, doc, vec![(None, raw)], previous, cancel).await {
                    return Some(result);
                }
            }
            Err(LspError::Remote(_)) => (),
            Err(_) => return None,
        }
        cancel.check().ok()?;
    }
    let params = json!({"textDocument": doc.document()});
    let raw = ask(doc, "textDocument/semanticTokens/full", params, cancel)
        .await
        .ok()?;
    decode(core, doc, vec![(None, raw)], None, cancel).await
}

async fn decode(
    core: &AsyncCx,
    doc: &Prepared,
    replies: Vec<(Option<Range<usize>>, RawJson)>,
    previous: Option<Arc<Tokens>>,
    cancel: &CancelToken,
) -> Option<ResultSet> {
    let caps = doc.server.capabilities()?;
    let text = doc.synced.text.clone();
    let encoding = doc.encoding;
    core.services()
        .cpu
        .run(Prio::Background, cancel.clone(), move |cancel| {
            let mut result = ResultSet::default();
            let legend = &provider(&caps)?.legend;
            for (range, raw) in replies {
                cancel.check().ok()?;
                let tokens = Tokens::decode(&raw, previous.as_deref())?;
                let spans = highlights(&tokens, legend, &text, encoding, cancel)?;
                if let Some(range) = range {
                    result
                        .spans
                        .extend(spans.into_iter().filter(|s| range.contains(&s.range.start)));
                } else {
                    result.spans = spans;
                    result.base = tokens.result_id.is_some().then(|| Arc::new(tokens));
                }
            }
            Some(result)
        })
        .await
        .ok()?
}

/// Unknown token types keep the language query's colour.
const CAPTURES: &[(&str, &str)] = &[
    ("namespace", "namespace"),
    ("type", "type"),
    ("class", "type"),
    ("struct", "type"),
    ("interface", "type"),
    ("typeParameter", "type.parameter"),
    ("enum", "type.enum"),
    ("enumMember", "type.enum.variant"),
    ("parameter", "variable.parameter"),
    ("variable", "variable"),
    ("property", "property"),
    ("function", "function"),
    ("method", "function.method"),
    ("macro", "function.macro"),
    ("keyword", "keyword"),
    ("modifier", "keyword.modifier"),
    ("comment", "comment"),
    ("string", "string"),
    ("number", "number"),
    ("regexp", "string.regexp"),
    ("operator", "operator"),
    ("decorator", "attribute"),
];

/// Keep the method face even for `defaultLibrary` methods.
const MODIFIED: &[(&str, &str, &str)] = &[
    ("type", "declaration", "type.definition"),
    ("type", "definition", "type.definition"),
    ("type", "defaultLibrary", "type.builtin"),
    ("variable", "readonly", "constant"),
    ("comment", "documentation", "comment.documentation"),
];

struct Capture {
    face: Face,
    modified: Vec<(u32, Face)>,
}

impl Capture {
    fn resolve(kind: &str, legend: &SemanticTokensLegend) -> Option<Self> {
        let (_, name) = CAPTURES.iter().find(|(ty, _)| *ty == kind)?;
        let face = Face::by_name(name)?;
        let modified = MODIFIED
            .iter()
            .filter(|(base, _, _)| base == name)
            .filter_map(|(_, modifier, capture)| {
                let bit = legend
                    .token_modifiers
                    .iter()
                    .take(32)
                    .position(|m| m.as_str() == *modifier)?;
                Some((1 << bit, Face::by_name(capture)?))
            })
            .collect();
        Some(Self { face, modified })
    }

    fn token(&self, range: Range<usize>, bits: u32) -> Token {
        let mut token = Token::new(range, self.face);
        if let Some((_, face)) = self.modified.iter().find(|(mask, _)| bits & mask != 0) {
            token.face = *face;
        }
        token
    }
}

fn highlights(
    tokens: &Tokens,
    legend: &SemanticTokensLegend,
    text: &Text,
    encoding: PositionEncoding,
    cancel: &CancelToken,
) -> Option<Vec<Token>> {
    let types: Vec<_> = legend
        .token_types
        .iter()
        .map(|kind| Capture::resolve(kind.as_str(), legend))
        .collect();
    let mut spans = Vec::new();
    let mut end = 0;
    for (i, (range, kind, bits)) in tokens.ranges(text, encoding).enumerate() {
        if i % 256 == 0 {
            cancel.check().ok()?;
        }
        let Some(capture) = types.get(kind).and_then(Option::as_ref) else {
            continue;
        };
        if range.is_empty() || range.start < end {
            continue;
        }
        end = range.end;
        spans.push(capture.token(range, bits));
    }
    Some(spans)
}
