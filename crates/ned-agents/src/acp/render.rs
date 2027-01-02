// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Each item owns its final newline. Insert chunks before it so interleaved messages
//! stay within their original ranges.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use agent_client_protocol_schema::v1::{
    ContentBlock, EmbeddedResourceResource, PermissionOptionId, PermissionOptionKind, PlanEntryStatus,
    ToolCallContent, ToolKind,
};
use ned_acp::client::PermissionAsk;
use ned_acp::conn::Delta;
use ned_acp::decode::{Item, PlanBody, Role};
use ned_acp::thread::{
    Block, CallChange, CallStatus, Delta as Change, Entry, EntryId, Mirror, Notice, ToolCall,
};
use ned_base::{BufferId, CancelToken, ItemKey, Pos, SessionId, defer_drop};
use ned_core::command::Invocation;
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::files::diff::changed_text;
use ned_core::list::index::ItemData;
use ned_core::list::{Item as Row, ItemKind};
use ned_core::session::restore::deferred_reader;
use ned_core::{CmdError, CmdResult, Cx, Editor, TaskScope};
use ned_platform::path::relative;
use ned_text::{
    Assoc, ChangeSet, DecorKind, DecorScope, Decoration, Gravity, PreparedChange, SelectionSet, SpanKeys,
    SpanPatch, SpanTree, Text,
};
use rustc_hash::{FxHashMap, FxHashSet};

use super::buffer::{self, Style, first_line, multiline, shown, write};
use super::visit;
use super::{input, markdown, permission, reply, session, status};
use crate::notify;
use crate::session::AgentState;
use crate::{composer, context, hub, list};

#[derive(Default)]
struct Body {
    text: String,
    links: Vec<Decoration>,
}

const LINKS: &str = "agent-resource-links";

fn links_at(mut links: Vec<Decoration>, start: Pos) -> Vec<Decoration> {
    for link in &mut links {
        link.range.start += start;
        link.range.end += start;
    }
    links
}

fn add_links(ed: &mut Editor, b: BufferId, start: Pos, links: Vec<Decoration>) {
    if links.is_empty() {
        return;
    }
    let ns = ned_core::decor::namespace(ed, LINKS);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.derived().decor.extend(ns, links_at(links, start));
    }
}

#[derive(Default)]
struct Transcript {
    entries: FxHashMap<EntryId, (ItemKey, Style)>,
    /// Live entries ending in CR. Even a cancelled tool can still send the matching LF.
    pending_cr: Option<FxHashSet<EntryId>>,
    calls: FxHashMap<EntryId, Box<ToolCall>>,
    refused: FxHashSet<EntryId>,
    diffs: FxHashMap<EntryId, (CancelToken, Option<permission::Lines>)>,
    steps: Vec<EntryId>,
    after_user: bool,
    /// The tool waiting for an answer and whether the question shows its diff.
    question: Option<(EntryId, bool)>,
    thinking: Option<(ItemKey, Instant)>,
}

struct Request;

pub(super) fn request(ed: &mut Editor, inv: &Invocation, forward: bool) -> CmdResult {
    ed.flush(inv.buffer);
    let buffer = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?;
    let view = ed.views.get_mut(inv.view).ok_or(CmdError::Cancelled)?;
    let items = &buffer.items;
    let head = view.sels.primary().head;
    let is_request = |_: ItemKey, row: &Row| row.payload.as_ref().is_some_and(|p| p.is::<Request>());
    let key = if forward {
        items.next_after(head, is_request)
    } else {
        items.prev_before(head, is_request)
    };
    if let Some(at) = key.and_then(|key| items.range(key)) {
        view.sels = SelectionSet::new(at.start);
        let mut top = view.layout.top();
        top.block = buffer.text().line_of(at.start);
        top.row = 0;
        top.px = 0;
        view.layout.set_top(top);
    }
    Ok(())
}

/// Permission rows follow the tool even when later entries are already on screen.
pub(super) fn call_end(ed: &Editor, b: BufferId, entry: EntryId) -> Option<Pos> {
    let buffer = ed.buffers.get(b)?;
    let transcript = buffer.ext.get::<Transcript>()?;
    let &(key, _) = transcript.entries.get(&entry)?;
    Some(buffer.items.range(key)?.end)
}

/// Resolve a supplied line when a visit does not already have a diff row.
pub(super) fn call_at(ed: &Editor, b: BufferId, key: ItemKey) -> Option<&ToolCall> {
    let thread = ed.buffers.get(b)?.ext.get::<Transcript>()?;
    let id = thread
        .entries
        .iter()
        .find_map(|(id, &(k, _))| (key == k).then_some(id))?;
    thread.calls.get(id).map(Box::as_ref)
}

/// Hide the tool's copy of the diff when the question includes a highlighted preview.
pub(super) fn set_question(cx: &mut Cx<'_>, b: BufferId, question: Option<(EntryId, bool)>) {
    edit(cx, b, |thread, cx| {
        let previous = std::mem::replace(&mut thread.question, question);
        if let Some((entry, preview)) = question.or(previous) {
            thread.show_call(cx, b, entry, preview);
        }
    });
}

/// A retry reuses the text and its folds. Entry ids start over on each connection.
pub(super) fn reset(ed: &mut Editor, id: SessionId) {
    if let Some(b) = session::buffer_of(ed, id)
        && let Some(buffer) = ed.buffers.get_mut(b)
        && let Some(old) = buffer.ext.insert(Transcript::default())
    {
        defer_drop(old);
    }
}

pub(super) fn clear(cx: &mut Cx<'_>, b: BufferId) {
    let Some((end, _)) = buffer::parts(cx.editor(), b) else {
        return;
    };
    markdown::clear(cx.editor(), b);
    if end != 0 && !write(cx, b, 0..end, "", Style::Plain) {
        return;
    }
    let ed = cx.editor();
    reply::clear(ed, b);
    for (_, view) in ed.views.iter_mut().filter(|(_, v)| v.buffer == b) {
        view.layout.adjust_top(Default::default());
    }
    if let Some(buf) = ed.buffers.get_mut(b) {
        buf.items.retire();
        buf.ext.remove::<input::Folds>();
        buf.ext.insert(Transcript::default());
    }
}

#[derive(Default)]
pub(super) struct Replay {
    text: Arc<str>,
    prefix: Text,
    spans: SpanTree,
    items: ItemData,
    rows: Vec<(EntryId, Style, Option<String>)>,
    requests: Vec<String>,
    links: Vec<Decoration>,
    transcript: Transcript,
    reply: reply::Reply,
    prompt: Option<String>,
}

impl Replay {
    pub(super) fn prepare(
        history: Mirror,
        dir: &Path,
        style_for: impl Fn(Style) -> SpanPatch,
        cancel: &CancelToken,
    ) -> Option<Self> {
        let mut replay = Self::default();
        let mut text = String::new();
        for (id, entry) in history.entries() {
            cancel.check().ok()?;
            let (head, style, body) = replay.transcript.format_entry(id, entry, dir);
            if replay.transcript.gap(style) {
                replay
                    .spans
                    .set(text.len()..text.len() + 1, &style_for(Style::Plain));
                text.push('\n');
            }
            let start = text.len();
            text.push_str(&head);
            text.push('\n');
            let from = text.len();
            replay.spans.set(start..from, &style_for(style));
            let base = if matches!(style, Style::Heading | Style::Tool) {
                from
            } else {
                start
            };
            replay.links.extend(links_at(body.links, base));
            if !matches!(style, Style::Agent) && !body.text.is_empty() {
                text.push_str(&body.text);
                text.push('\n');
                replay.spans.set(from..text.len(), &style_for(Style::Body));
            }
            replay
                .transcript
                .index(&mut replay.items, id, start..text.len(), style);
            let source = matches!(style, Style::Agent).then_some(body.text);
            replay.rows.push((id, style, source));
        }
        replay.requests = history
            .entries()
            .rev()
            .filter_map(|(_, entry)| match entry {
                Entry::Message(message) if message.role == Role::User => Some(
                    message
                        .blocks
                        .iter()
                        .filter_map(|block| match block {
                            Block::Text(text) => Some(multiline(text)),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .take(composer::HISTORY)
            .collect();
        replay.prompt = replay.reply.replay(&history);
        replay.prefix = Text::from(text.as_str());
        replay.text = Arc::from(text);
        Some(replay)
    }

    /// Use the live status and draft. Both can change while the replay is being prepared.
    pub(super) fn install(mut self, cx: &mut Cx<'_>, b: BufferId, id: SessionId) -> Option<()> {
        commit_buffer(cx, b);
        let ed = cx.editor();
        let (end, prompt) = buffer::parts(ed, b)?;
        let buf = ed.buffers.get(b)?;
        let text = buf.text();
        let old_line = text.line_of(end);
        let readers: Vec<_> = ed
            .views
            .iter()
            .filter(|(_, v)| {
                v.buffer == b
                    && deferred_reader(buf, v).is_none()
                    && v.sels
                        .as_slice()
                        .iter()
                        .any(|s| s.head < end || s.mark.is_some_and(|p| p < end))
            })
            .map(|(id, v)| (id, v.sels.clone()))
            .collect();
        let tail = text.rope().clone().split_off(text.rope().byte_to_char(end));
        let mut edits = ChangeSet::builder(text.len());
        edits.replace_shared(0..end, &self.text);
        let changes = edits.build();
        let change = PreparedChange {
            base: buf.version(),
            inverse: changes.invert(text),
            changes,
            result: self.prefix.appended(&Text::from_rope(tail)),
        };
        let offset = self.text.len();
        for (range, props) in buf.spans().extract(end..text.len(), SpanKeys::empty()) {
            self.spans.set(
                offset + range.start..offset + range.end,
                &SpanPatch {
                    keys: SpanKeys::all(),
                    props,
                },
            );
        }
        let before = change.base;
        cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .ok()?
            .apply_prepared(change)
            .ok()?;
        cx.editor().buffers.get_mut(b)?.items.retire();
        commit_buffer(cx, b)?;
        let ed = cx.editor();
        buffer::adjust_windows(ed, b, old_line, self.prefix.line_of(offset), end > 0);
        for (view, mut sels) in readers {
            sels.map_with(Assoc::After, |p, _| {
                if p < end {
                    self.prefix.floor_char_boundary(p.min(offset))
                } else {
                    offset + (p - end)
                }
            });
            ed.views[view].sels = sels;
        }
        markdown::clear(ed, b);
        let links = ned_core::decor::namespace(ed, LINKS);
        let buf = ed.buffers.get_mut(b)?;
        ned_core::kill::prefix_changed(buf, before, offset + (prompt - end));
        buf.items.install(self.items.into());
        buf.ext.remove::<input::Folds>();
        let derived = buf.derived();
        defer_drop(std::mem::replace(derived.spans, self.spans));
        derived.decor.replace(links, None, self.links);
        for (entry, style, source) in self.rows {
            self.transcript.decorate(cx, b, entry, style, source.as_deref());
        }
        let ed = cx.editor();
        ed.buffers.get_mut(b)?.ext.insert(self.transcript);
        let kind = Arc::clone(&buffer::thread(ed, b)?.kind);
        for request in self.requests.into_iter().rev() {
            if !request.trim().is_empty() && !composer::remembers(ed, &kind, &request) {
                composer::remember(ed, Arc::clone(&kind), &request);
            }
        }
        hub::acp_link(ed, id)?.reply = self.reply;
        if let Some(prompt) = self.prompt {
            list::note_prompt(cx, id, &prompt);
        }
        reply::complete(cx, id);
        Some(())
    }
}

pub(super) fn coalesce(deltas: impl IntoIterator<Item = Delta>) -> impl Iterator<Item = Delta> {
    let mut deltas = deltas.into_iter().peekable();
    std::iter::from_fn(move || {
        let mut delta = deltas.next()?;
        if let Delta::Thread(Change::Appended { id, text }) = &mut delta {
            while let Some(Delta::Thread(Change::Appended { id: next, text: more })) = deltas.peek()
                && *next == *id
            {
                text.push_str(more);
                let _ = deltas.next();
            }
        }
        Some(delta)
    })
}

/// A rejection can reach the editor before the first update for the failed call.
pub(super) fn answered(cx: &mut Cx<'_>, id: SessionId, ask: &PermissionAsk, option: &PermissionOptionId) {
    let rejected = ask.request.options.iter().any(|choice| {
        choice.id == *option
            && matches!(
                choice.kind,
                Some(PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways)
            )
    });
    let Some(b) = session::buffer_of(cx.editor(), id) else {
        return;
    };
    edit(cx, b, |thread, cx| {
        if rejected {
            thread.refused.insert(ask.entry);
        } else if !thread.refused.remove(&ask.entry) {
            return;
        }
        thread.show_call(cx, b, ask.entry, false);
    });
}

pub(super) fn update(cx: &mut Cx<'_>, id: SessionId, delta: &Delta) {
    match delta {
        Delta::Usage(usage) => return input::usage(cx.editor(), id, usage.used, usage.size),
        Delta::Thread(Change::Added(_, Entry::Notice(Notice::Failed(_))))
            if hub::was_killed(cx.editor(), id) =>
        {
            return;
        }
        Delta::Thread(_)
        | Delta::TurnStarted { .. }
        | Delta::TurnEnded(_)
        | Delta::Ready(_)
        | Delta::Ended(_) => {}
        _ => return,
    }
    let ed = cx.editor();
    let Some(b) = session::buffer_of(ed, id) else {
        return;
    };
    edit(cx, b, |thread, cx| {
        if let Delta::Thread(change) = delta {
            if matches!(change, Change::Added(_, Entry::Message(m)) if m.role != Role::User)
                || matches!(change, Change::Appended { .. } | Change::Pushed { .. })
                || matches!(change, Change::CallChanged(_, c) if c.terminal_output.is_some() || c.content.is_some())
            {
                status::received(cx, id);
            }
            thread.apply(cx, b, change);
        } else {
            if let Some(pending) = thread.pending_cr.take() {
                for entry in pending {
                    thread.append(cx, b, entry, &multiline("\r"));
                }
            }
            thread.finish_thought(cx, b);
            if matches!(delta, Delta::TurnEnded(_)) {
                markdown::finish(cx.editor(), b);
            }
            if matches!(delta, Delta::TurnStarted { .. }) {
                thread.pending_cr = Some(FxHashSet::default());
            }
        }
    });
}

fn edit(cx: &mut Cx<'_>, b: BufferId, f: impl FnOnce(&mut Transcript, &mut Cx<'_>)) {
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let mut transcript = buffer.ext.remove::<Transcript>().unwrap_or_default();
    f(&mut transcript, cx);
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.ext.insert(transcript);
    }
}

impl Transcript {
    fn apply(&mut self, cx: &mut Cx<'_>, b: BufferId, change: &Change) {
        match change {
            Change::Added(id, entry) => {
                self.finish_thought(cx, b);
                self.add(cx, b, *id, entry);
            }
            Change::Appended { id, text } => {
                let text = self.chunk(*id, text);
                self.append(cx, b, *id, &text);
            }
            Change::Pushed { id, block } => {
                if self.pending_cr.as_mut().is_some_and(|pending| pending.remove(id)) {
                    self.append(cx, b, *id, &multiline("\r"));
                }
                let Some(&(_, style)) = self.entries.get(id) else {
                    return;
                };
                let role = match style {
                    Style::Agent => Role::Agent,
                    Style::User => Role::User,
                    _ => Role::Thought,
                };
                let Some(buffer) = cx.editor().buffers.get(b) else {
                    return;
                };
                let mut body = Body::default();
                body.text.push('\n');
                self.push_block(*id, block, role, &buffer.dir, &mut body);
                if let Some(start) = self.append(cx, b, *id, &body.text) {
                    add_links(cx.editor(), b, start, body.links);
                }
            }
            Change::CallChanged(id, change) => self.change_call(cx, b, *id, change),
            Change::Replaced(id, entry) => {
                let Entry::Plan(plan) = entry else { return };
                let ed = cx.editor();
                let Some(&(key, _)) = self.entries.get(id) else {
                    return;
                };
                let Some(at) = range(ed, b, key) else { return };
                markdown::forget(ed, b, key, at.clone());
                let Some(buffer) = ed.buffers.get_mut(b) else {
                    return;
                };
                // A new item key discards a rendering still in flight for the previous plan.
                buffer.items.remove(key);
                let (text, style) = plan_text(&plan.body);
                let key = self.index(&mut buffer.items, *id, at.clone(), style);
                if matches!(style, Style::Agent) {
                    markdown::append(cx, b, key, &text);
                } else {
                    replace(cx, b, key, at.start..at.end - 1, &text, style);
                }
            }
            Change::Removed(id) => {
                if let Some((key, _)) = self.entries.remove(id)
                    && let Some(at) = range(cx.editor(), b, key)
                {
                    markdown::forget(cx.editor(), b, key, at.clone());
                    if write(cx, b, at, "", Style::Plain)
                        && let Some(buffer) = cx.editor().buffers.get_mut(b)
                    {
                        buffer.items.remove(key);
                    }
                }
            }
        }
    }

    fn holds_cr(&self, id: EntryId) -> bool {
        self.pending_cr
            .as_ref()
            .is_some_and(|pending| pending.contains(&id))
    }

    fn chunk(&mut self, id: EntryId, text: &str) -> String {
        let Some(pending) = &mut self.pending_cr else {
            return multiline(text);
        };
        if text.is_empty() {
            return String::new();
        }
        let bare = pending.remove(&id) && !text.starts_with('\n');
        let text = if let Some(prefix) = text.strip_suffix('\r') {
            pending.insert(id);
            prefix
        } else {
            text
        };
        let mut shown = multiline(text);
        if bare {
            shown.insert_str(0, &multiline("\r"));
        }
        shown
    }

    fn push_block(&mut self, id: EntryId, block: &Block, role: Role, dir: &Path, body: &mut Body) {
        match block {
            Block::Text(text) => body.text.push_str(&self.chunk(id, text)),
            Block::Content(content) if role != Role::Agent => {
                let user = (role == Role::User).then_some(dir);
                let text = content_text(content, user, body.text.len(), &mut body.links);
                body.text.push_str(&text);
            }
            _ => body.text.push_str(&block_text(block)),
        }
    }

    fn format_entry(&mut self, id: EntryId, entry: &Entry, dir: &Path) -> (String, Style, Body) {
        let mut body = Body::default();
        let (text, style) = match entry {
            Entry::Message(message) => {
                if message.role == Role::User {
                    body.text.push('\n');
                }
                for (index, block) in message.blocks.iter().enumerate() {
                    if index != 0 {
                        body.text.push('\n');
                    }
                    self.push_block(id, block, message.role, dir, &mut body);
                }
                match message.role {
                    Role::Agent => (String::new(), Style::Agent),
                    Role::User => (std::mem::take(&mut body.text), Style::User),
                    Role::Thought => ("Thinking".to_owned(), Style::Heading),
                }
            }
            Entry::ToolCall(call) => {
                let refused = self.refused.contains(&id);
                if let Some(pending) = &mut self.pending_cr
                    && call.terminal_output.ends_with('\r')
                {
                    pending.insert(id);
                }
                body = output(call, None, self.holds_cr(id));
                self.calls.insert(id, call.clone());
                let (state, _) = state(call, refused, false);
                (heading(call, dir, state, None).text, Style::Tool)
            }
            Entry::Plan(plan) => {
                let (text, style) = plan_text(&plan.body);
                if matches!(style, Style::Agent) {
                    body.text = text;
                    (String::new(), style)
                } else {
                    (text, style)
                }
            }
            Entry::Notice(notice) => {
                let text = match notice {
                    Notice::Failed(why) => format!("Failed: {}", first_line(why)),
                    Notice::Stopped(reason) => first_line(&reason.to_string()),
                };
                (text, Style::Quiet)
            }
        };
        (text, style, body)
    }

    fn gap(&mut self, style: Style) -> bool {
        let after = std::mem::replace(&mut self.after_user, matches!(style, Style::User));
        after && matches!(style, Style::Tool | Style::Heading | Style::Quiet)
    }

    fn index(&mut self, items: &mut ItemData, id: EntryId, mut range: Range<Pos>, style: Style) -> ItemKey {
        let section = matches!(style, Style::Heading | Style::Tool);
        let kind = if section {
            ItemKind::Section { depth: 1 }
        } else {
            ItemKind::Entry
        };
        let mut row = Row::new(kind).with_mouse(0..0);
        if matches!(style, Style::User) {
            // Land on the request, past the blank line separating it from the previous turn.
            range.start += 1;
            row = row.with_payload(Arc::new(Request));
        }
        if let Some(call) = self.calls.get(&id) {
            row.target = visit::call_target(call);
        }
        let key = items.push(range, row);
        self.entries
            .insert(id, (key, if section { Style::Body } else { style }));
        key
    }

    fn add(&mut self, cx: &mut Cx<'_>, b: BufferId, id: EntryId, entry: &Entry) {
        let Some((end, _)) = buffer::parts(cx.editor(), b) else {
            return;
        };
        let Some(buffer) = cx.editor().buffers.get(b) else {
            return;
        };
        let (mut text, style, body) = self.format_entry(id, entry, &buffer.dir);
        let gap = self.gap(style);
        if gap {
            text.insert(0, '\n');
        }
        text.push('\n');
        if !write(cx, b, end..end, &text, style) {
            return;
        }
        let Some(buffer) = cx.editor().buffers.get_mut(b) else {
            return;
        };
        let start = end + usize::from(gap);
        let key = self.index(&mut buffer.items, id, start..end + text.len(), style);
        if matches!(style, Style::Heading) {
            self.thinking = Some((key, cx.services().clock.now()));
        }
        if !matches!(style, Style::Agent) && !body.text.is_empty() {
            self.append(cx, b, id, &body.text);
        }
        let base = if matches!(style, Style::Heading | Style::Tool) {
            end + text.len()
        } else {
            start
        };
        add_links(cx.editor(), b, base, body.links);
        self.decorate(cx, b, id, style, Some(&body.text));
    }

    fn decorate(&mut self, cx: &mut Cx<'_>, b: BufferId, id: EntryId, style: Style, source: Option<&str>) {
        let Some(&(key, _)) = self.entries.get(&id) else {
            return;
        };
        if matches!(style, Style::Tool) {
            self.steps.push(id);
            self.prepare_diff(cx, b, id);
            self.show_call(cx, b, id, false);
            return;
        }
        match style {
            Style::User => input::request(cx.editor(), b, key),
            Style::Heading => input::draw(cx.editor(), b, key),
            Style::Agent => {
                self.group(cx, b);
                markdown::append(cx, b, key, source.unwrap_or_default());
            }
            _ => {}
        }
        if !matches!(style, Style::Heading) {
            self.steps.clear();
        }
    }

    fn append(&self, cx: &mut Cx<'_>, b: BufferId, id: EntryId, text: &str) -> Option<Pos> {
        if text.is_empty() {
            return None;
        }
        let &(key, style) = self.entries.get(&id)?;
        let at = range(cx.editor(), b, key)?;
        if matches!(style, Style::Agent) {
            markdown::append(cx, b, key, text);
            return None;
        }
        let end = at.end - 1;
        if matches!(style, Style::Body) && heading_end(cx.editor(), b, at.start) == Some(end) {
            if write(cx, b, end..end, &format!("\n{text}"), style) {
                input::draw(cx.editor(), b, key);
                return Some(end + 1);
            }
            None
        } else {
            if !write(cx, b, end..end, text, style) {
                return None;
            }
            if matches!(style, Style::User) {
                input::request(cx.editor(), b, key);
            }
            Some(end)
        }
    }

    fn finish_thought(&mut self, cx: &mut Cx<'_>, b: BufferId) {
        if let Some((key, since)) = self.thinking.take() {
            let duration = cx.services().clock.now().saturating_duration_since(since);
            let title = format!("Thought for {} s", duration.as_secs());
            if let Some(at) = range(cx.editor(), b, key)
                && let Some(end) = heading_end(cx.editor(), b, at.start)
            {
                let fold = input::section_fold(cx.editor(), b, key, end + 1..at.end, 0);
                replace(cx, b, key, at.start..end, &title, Style::Heading);
                input::draw_section(cx.editor(), b, key, fold);
            }
        }
    }

    fn change_call(&mut self, cx: &mut Cx<'_>, b: BufferId, id: EntryId, change: &CallChange) {
        let Some(&(key, _)) = self.entries.get(&id) else {
            return;
        };
        let more = self.chunk(id, change.terminal_output.as_deref().unwrap_or_default());
        let Some(call) = self.calls.get_mut(&id) else {
            return;
        };
        let retitled = change.title.is_some()
            || change.raw_input.is_some()
            || change.name.is_some()
            || change.kind.is_some();
        let previous = retitled.then(|| script(call).map(Cow::into_owned));
        let first_output = change.terminal_output.is_some() && call.terminal_output.is_empty();
        call.apply(change);
        if (change.locations.is_some()
            || change.content.is_some()
            || change.raw_input.is_some()
            || change.kind.is_some())
            && let Some(buffer) = cx.editor().buffers.get_mut(b)
            && let Some(row) = buffer.items.get_mut(key)
        {
            row.target = visit::call_target(call);
        }
        let first = range(cx.editor(), b, key)
            .is_some_and(|at| heading_end(cx.editor(), b, at.start) == Some(at.end - 1));
        // Only an empty body can accept the first terminal chunk without a separator.
        let replacing = change.content.is_some()
            || change.raw_output.is_some()
            || change.locations.is_some()
            || first_output && !first
            || previous.is_some_and(|old| old.as_deref() != script(call).as_deref());
        if change.content.is_some() || change.locations.is_some() {
            self.prepare_diff(cx, b, id);
        }
        if !replacing && !more.is_empty() {
            self.append(cx, b, id, &more);
            if !first && !retitled && change.status.is_none() && change.terminal_exit.is_none() {
                return;
            }
        }
        self.show_call(cx, b, id, replacing);
    }

    fn show_call(&self, cx: &mut Cx<'_>, b: BufferId, id: EntryId, replace_output: bool) {
        let Some(&(key, _)) = self.entries.get(&id) else {
            return;
        };
        let Some(call) = self.calls.get(&id) else { return };
        let ed = cx.editor();
        let Some(buffer) = ed.buffers.get(b) else { return };
        let Some(at) = buffer.items.range(key) else { return };
        let Some(end) = heading_end(ed, b, at.start) else {
            return;
        };
        let waiting = self.question.is_some_and(|(entry, _)| entry == id);
        let (state, label) = state(call, self.refused.contains(&id), waiting);
        let diff = self
            .diffs
            .get(&id)
            .and_then(|(_, lines)| lines.as_ref())
            .filter(|_| self.question != Some((id, true)));
        let title = heading(call, &buffer.dir, state, diff);
        let script_lines = script(call).map_or(0, |s| s.lines().count() as u32);
        let preview = if diff.is_some() && script_lines == 0 {
            15
        } else {
            0
        };
        let fold = input::section_fold(ed, b, key, end + 1..at.end, preview);
        if replace_output {
            replace_body(cx, b, key, output(call, diff, self.holds_cr(id)));
        }
        // A decision can change which side to visit without changing the diff.
        if let Some(row) = cx
            .editor()
            .buffers
            .get_mut(b)
            .and_then(|buf| buf.items.get_mut(key))
        {
            visit::set_edits(
                row,
                title.names,
                script_lines,
                self.refused.contains(&id),
                diff.map_or_else(Vec::new, |lines| lines.preview.clone()),
            );
        }
        replace(cx, b, key, at.start..end, &title.text, Style::Tool);
        let diff = diff.map(|lines| (lines, script_lines));
        input::tool_faces(cx.editor(), b, key, state, label, is_command(call), diff);
        input::draw_section(cx.editor(), b, key, fold);
    }

    fn prepare_diff(&mut self, cx: &mut Cx<'_>, b: BufferId, id: EntryId) {
        if let Some((old, _)) = self.diffs.remove(&id) {
            old.cancel();
        }
        let Some(call) = self.calls.get(&id) else { return };
        let content: Vec<_> = call
            .content
            .iter()
            .filter(|item| matches!(item, Item::Known(ToolCallContent::Diff(_))))
            .cloned()
            .collect();
        if content.is_empty() {
            return;
        }
        let cancel = CancelToken::detached();
        self.diffs.insert(id, (cancel.clone(), None));
        let job = permission::prepare_diff(cx, b, content, call.locations.clone(), cancel.clone(), false);
        cx.spawn(TaskScope::Detached, "agents.diff", move |core| {
            Box::pin(async move {
                let Ok(lines) = job.await else { return };
                let _ = core.update(|cx| {
                    edit(cx, b, |thread, cx| {
                        if let Some((current, result)) = thread.diffs.get_mut(&id)
                            && current.same(&cancel)
                        {
                            *result = Some(lines);
                            thread.show_call(cx, b, id, true);
                        }
                    })
                });
            })
        });
    }

    fn group(&self, cx: &mut Cx<'_>, b: BufferId) {
        let mut run: Option<Range<Pos>> = None;
        let mut count = 0;
        for id in self.steps.iter().rev() {
            let at = self
                .calls
                .get(id)
                .filter(|call| !call.status.is_open() && !self.diffs.contains_key(id))
                .and_then(|_| self.entries.get(id))
                .and_then(|&(key, _)| range(cx.editor(), b, key));
            if let Some(previous) = &run
                && at.as_ref().is_none_or(|next| next.end != previous.start)
            {
                Self::fold_steps(cx, b, run.take(), count);
                count = 0;
            }
            if let Some(at) = at {
                run = Some(at.start..run.map_or(at.end, |r| r.end));
                count += 1;
            }
        }
        Self::fold_steps(cx, b, run, count);
    }

    fn fold_steps(cx: &mut Cx<'_>, b: BufferId, run: Option<Range<Pos>>, count: usize) {
        let Some(at) = run.filter(|_| count > 1) else {
            return;
        };
        if input::reading(cx.editor(), b, at.clone()) {
            return;
        }
        let title = format!("  {count} steps\n");
        if write(cx, b, at.start..at.start, &title, Style::Heading)
            && let Some(buffer) = cx.editor().buffers.get_mut(b)
        {
            let row = Row::new(ItemKind::Section { depth: 0 })
                .with_mouse(0..0)
                .with_payload(Arc::new(input::Steps));
            let key = buffer.items.insert(at.start..at.end + title.len(), row);
            input::draw(cx.editor(), b, key);
        }
    }
}

fn range(ed: &Editor, b: BufferId, key: ItemKey) -> Option<Range<Pos>> {
    ed.buffers.get(b)?.items.range(key)
}

fn heading_end(ed: &Editor, b: BufferId, start: Pos) -> Option<Pos> {
    let text = ed.buffers.get(b)?.text();
    Some(text.line_range(text.line_of(start)).end)
}

fn replace_body(cx: &mut Cx<'_>, b: BufferId, key: ItemKey, body: Body) {
    let ed = cx.editor();
    let Some(at) = range(ed, b, key) else { return };
    let Some(end) = heading_end(ed, b, at.start) else {
        return;
    };
    let mut results = body.text;
    if !results.is_empty() {
        results.insert(0, '\n');
    }
    replace(cx, b, key, end..at.end - 1, &results, Style::Body);
    let ed = cx.editor();
    let ns = ned_core::decor::namespace(ed, LINKS);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer
            .derived()
            .decor
            .replace(ns, Some(end..end + results.len()), links_at(body.links, end + 1));
    }
}

/// An item excludes insertions at its start. Put that edge back after replacing its heading or plan.
fn replace(cx: &mut Cx<'_>, b: BufferId, key: ItemKey, at: Range<Pos>, text: &str, style: Style) {
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let Some(old) = buffer.items.range(key) else {
        return;
    };
    let before = buffer.text().slice(at.clone()).to_cow();
    let changes = if input::reading(ed, b, at.clone()) {
        ned_text::diff::word_changes(&before, text)
    } else {
        let (part, added) = changed_text(&before, text);
        let mut changes = ChangeSet::builder(before.len());
        changes.replace(part, added);
        changes.build()
    };
    if changes.is_empty() {
        return;
    }
    let new = old.start..old.end - at.len() + text.len();
    if buffer::rewrite(cx, b, at.start, &changes, style)
        && let Some(buffer) = cx.editor().buffers.get_mut(b)
    {
        buffer.items.set_range(key, new);
    }
}

fn plan_text(body: &PlanBody) -> (String, Style) {
    match body {
        PlanBody::Items(items) => {
            let mut text = String::new();
            for item in items {
                let mark = match item.status {
                    Some(PlanEntryStatus::Completed) => 'x',
                    Some(PlanEntryStatus::InProgress) => '>',
                    _ => ' ',
                };
                let _ = write!(text, "\n- [{mark}] {}", first_line(&item.content));
            }
            (text, Style::Plain)
        }
        PlanBody::Markdown { content, .. } => (content.clone(), Style::Agent),
        PlanBody::Unsupported(kind) => (unsupported(kind), Style::Plain),
    }
}

fn unsupported(kind: &str) -> String {
    format!("Unsupported content (type {})", first_line(kind))
}

/// Markdown shared by the transcript and Insert Reply. Keep text chunks intact
/// until their caller can recognize a CRLF split across chunks.
pub(super) fn block_text(block: &Block) -> Cow<'_, str> {
    let content = match block {
        Block::Text(text) => return Cow::Borrowed(text),
        Block::Unsupported(kind) => return Cow::Owned(unsupported(kind)),
        Block::Content(content) => content.as_ref(),
    };
    if let ContentBlock::Resource(resource) = content
        && let EmbeddedResourceResource::TextResourceContents(text) = &resource.resource
    {
        return Cow::Owned(context::fenced(&first_line(&text.uri), &multiline(&text.text)));
    }
    let text = match content {
        ContentBlock::ResourceLink(link) if !link.uri.is_empty() && shown(&link.uri) == link.uri => {
            let label = first_line(&link.name)
                .replace('\\', "\\\\")
                .replace('[', "\\[")
                .replace(']', "\\]");
            let url = link.uri.replace('<', "%3C").replace('>', "%3E");
            format!("[{label}](<{url}>)")
        }
        _ => content_text(content, None, 0, &mut Vec::new()),
    };
    Cow::Owned(text)
}

fn attachment(dir: &Path, uri: &str, name: Option<&str>) -> Option<String> {
    let path = ned_platform::file_uri::to_path(uri)?;
    // The link name is the prompt's label, even for a temporary clipboard image.
    let mut label = match name.filter(|n| !n.is_empty()) {
        Some(name) => context::at(name),
        None => context::at(&relative(dir, &path)),
    };
    if let Some((_, lines)) = uri.split_once("#L") {
        let _ = write!(label, "#L{lines}");
    }
    Some(first_line(&label))
}

fn content_text(
    block: &ContentBlock,
    user: Option<&Path>,
    start: Pos,
    links: &mut Vec<Decoration>,
) -> String {
    let (uri, label) = match block {
        ContentBlock::Text(text) => return multiline(&text.text),
        ContentBlock::ResourceLink(link) => {
            let label = user
                .and_then(|dir| attachment(dir, &link.uri, Some(&link.name)))
                .unwrap_or_else(|| first_line(&link.name));
            (&link.uri, label)
        }
        ContentBlock::Resource(resource) => match &resource.resource {
            EmbeddedResourceResource::TextResourceContents(text) => {
                let Some(label) = user.and_then(|dir| attachment(dir, &text.uri, None)) else {
                    return first_line(&text.uri);
                };
                (&text.uri, label)
            }
            _ => return unsupported("resource"),
        },
        ContentBlock::Image(_) => return "[Image]".to_owned(),
        ContentBlock::Audio(_) => return unsupported("audio"),
        _ => return unsupported("unknown"),
    };
    if !label.is_empty() && !uri.is_empty() && shown(uri) == *uri {
        links.push(Decoration {
            range: start..start + label.len(),
            kind: DecorKind::Button {
                command: "markdown.open_link".into(),
                args: Some(serde_json::json!([uri]).to_string().into()),
            },
            // The resource URI takes precedence over Markdown in its label.
            priority: 40,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Right, Gravity::Left),
            evaporate: true,
            data: None,
        });
    }
    label
}

fn state(call: &ToolCall, refused: bool, waiting: bool) -> (AgentState, &'static str) {
    match call.status {
        _ if waiting => (AgentState::Blocked, "waiting"),
        _ if refused => (AgentState::Error, "refused"),
        CallStatus::Pending | CallStatus::InProgress => (AgentState::Working, "running"),
        CallStatus::Completed => (AgentState::Done, "done"),
        CallStatus::Failed => (AgentState::Error, "failed"),
        CallStatus::Interrupted => (AgentState::Error, "interrupted"),
        CallStatus::Cancelled => (AgentState::Idle, "cancelled"),
    }
}

struct Heading {
    text: String,
    names: Vec<(Range<Pos>, PathBuf)>,
}

fn heading(call: &ToolCall, dir: &Path, state: AgentState, diff: Option<&permission::Lines>) -> Heading {
    let mut paths = Vec::new();
    let mut seen = FxHashSet::default();
    for item in &call.content {
        if let Item::Known(ToolCallContent::Diff(edit)) = item
            && seen.insert(&edit.path)
        {
            paths.push(edit.path.as_path());
        }
    }
    if paths.len() == 1 && is_command(call) {
        paths.clear();
    } else if paths.is_empty() && !is_command(call) {
        paths.extend(visit::edit_path(call));
    }
    let mut text = format!("{} ", notify::glyph(state));
    let mut names = Vec::with_capacity(paths.len());
    if paths.is_empty() {
        text.push_str(&first_line(&tool_title(call)));
    } else {
        // Keep each label tied to its path even when it contains spaces or commas.
        for path in paths {
            if !names.is_empty() {
                text.push_str(", ");
            }
            let start = text.len();
            text.push_str(&first_line(&relative(dir, path)));
            names.push((start..text.len(), path.to_owned()));
        }
    }
    // The tool can complete successfully even when the command it ran failed.
    if let Some(exit) = &call.terminal_exit {
        if let Some(code) = exit.code.filter(|code| *code != 0) {
            let _ = write!(text, "  exit {code}");
        }
        if let Some(signal) = exit.signal.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let _ = write!(text, "  signal {}", first_line(signal));
        }
    }
    if let Some(diff) = diff {
        let _ = write!(text, "  +{} -{}", diff.added, diff.removed);
    }
    Heading { text, names }
}

fn is_command(call: &ToolCall) -> bool {
    matches!(call.kind, ToolKind::Execute)
        || call.raw_input.as_ref().is_some_and(|v| v["command"].is_string())
}

pub(super) fn tool_title(call: &ToolCall) -> Cow<'_, str> {
    let title = call.summary();
    if let Some(command) = call.raw_input.as_ref().and_then(|v| v.get("command")?.as_str())
        && !command.trim().is_empty()
        && command.trim() != title
        && command.strip_prefix('"').and_then(|s| s.strip_suffix('"')) != Some(title)
    {
        return Cow::Owned(format!("{title}  $ {command}"));
    }
    Cow::Borrowed(title)
}

fn script(call: &ToolCall) -> Option<Cow<'_, str>> {
    let title = tool_title(call);
    (is_command(call) && title.contains('\n')).then_some(title)
}

fn output(call: &ToolCall, diff: Option<&permission::Lines>, hold_cr: bool) -> Body {
    let mut links = Vec::new();
    let mut text = diff.map_or_else(String::new, |lines| lines.text.clone());
    for item in &call.content {
        match item {
            Item::Known(ToolCallContent::Diff(_)) => continue,
            Item::Known(ToolCallContent::Content(block)) => {
                let label = content_text(&block.content, None, text.len(), &mut links);
                text.push_str(&label);
                if let ContentBlock::Resource(resource) = &block.content
                    && let EmbeddedResourceResource::TextResourceContents(contents) = &resource.resource
                    && !contents.text.is_empty()
                {
                    if !label.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&multiline(&contents.text));
                }
                text.push('\n');
            }
            Item::Known(ToolCallContent::Terminal(_)) => {}
            Item::Known(_) => {
                let _ = writeln!(text, "{}", unsupported("unknown"));
            }
            Item::Unsupported(kind) => {
                let _ = writeln!(text, "{}", unsupported(kind));
            }
        }
    }
    // Raw output substitutes for missing structured content. Terminal chunks
    // are a separate stream and can follow either form of the result.
    if text.is_empty() {
        if let Some(raw) = &call.raw_output
            && !call
                .content
                .iter()
                .any(|item| matches!(item, Item::Known(ToolCallContent::Diff(_))))
        {
            text = match raw.as_str() {
                Some(s) => multiline(s),
                None => multiline(&raw.to_string()),
            };
            if !call.terminal_output.is_empty() && !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
        }
    } else if call.terminal_output.is_empty() {
        text.pop();
    }
    if !call.terminal_output.is_empty() {
        let output = &call.terminal_output;
        let output = if hold_cr {
            output.strip_suffix('\r').unwrap_or(output)
        } else {
            output
        };
        text.push_str(&multiline(output));
    }
    if let Some(command) = script(call) {
        let mut body = multiline(&command);
        if !text.is_empty() {
            body.push('\n');
            links = links_at(links, body.len());
            body.push_str(&text);
        }
        text = body;
    }
    Body { text, links }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_acp::{decode, thread::Thread};
    use serde_json::json;

    fn render_tool(update: serde_json::Value) -> (String, Body) {
        let params = json!({"sessionId": "s", "update": update});
        let decoded = decode::session_update(params.to_string().as_bytes()).expect("tool update");
        let mut thread = Thread::new();
        thread.apply(decoded.update);
        let (id, entry) = thread.entries().next().expect("tool entry");
        let (heading, _, body) = Transcript::default().format_entry(id, entry, Path::new("."));
        (heading, body)
    }

    #[test]
    fn a_completed_tool_shows_the_commands_exit_or_signal() {
        for (exit, expected) in [
            (json!({"exit_code": 0}), "✓ Check"),
            (json!({"exit_code": 7}), "✓ Check  exit 7"),
            (json!({"signal": "SIGTERM"}), "✓ Check  signal SIGTERM"),
            (
                json!({"exit_code": 137, "signal": "SIGKILL"}),
                "✓ Check  exit 137  signal SIGKILL",
            ),
        ] {
            let (heading, _) = render_tool(json!({
                "sessionUpdate": "tool_call", "toolCallId": "t1", "kind": "execute",
                "title": "Check", "status": "completed", "_meta": {"terminal_exit": exit}
            }));
            assert_eq!(heading, expected);
        }
    }

    #[test]
    fn tool_results_include_embedded_text_before_the_next_link() {
        let (_, body) = render_tool(json!({
            "sessionUpdate": "tool_call", "toolCallId": "t1", "rawOutput": "redundant",
            "content": [
                {"type": "content", "content": {"type": "resource", "resource": {
                    "uri": "tool://result", "text": "one\r\n\ttwo\u{1b}"
                }}},
                {"type": "content", "content": {
                    "type": "resource_link", "name": "details", "uri": "tool://details"
                }}
            ]
        }));
        assert_eq!(body.text, "tool://result\none\n\ttwo\\u{1b}\ndetails");
        assert_eq!(body.links.len(), 1);
        assert_eq!(&body.text[body.links[0].range.clone()], "details");
    }
}
