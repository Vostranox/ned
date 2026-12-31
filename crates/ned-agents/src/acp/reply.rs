// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Copy the original reply independently of how the thread displays it.

use std::sync::Arc;

use agent_client_protocol_schema::IndexMap;
use ned_acp::conn::{Delta, TurnEnd};
use ned_acp::decode::{Role, Stop};
use ned_acp::thread::{Block, Delta as Change, Entry, EntryId, Mirror};
use ned_base::{BufferId, CancelToken, Prio, SessionId};
use ned_core::{AsyncCx, CmdError, Cx};
use ned_text::{Anchor, Gravity};

use super::session::Phase;
use super::{buffer, render, session};
use crate::{detect, hub, list, list_buffer};

#[derive(Default)]
pub(crate) struct Reply {
    complete: bool,
    messages: Arc<IndexMap<EntryId, String>>,
    /// Keep earlier entries in the map so a late chunk of a progress message stays with it.
    after_tool: usize,
}

/// The answer outlives the connection. Its entry ids do not.
pub(crate) struct Completed {
    messages: Arc<IndexMap<EntryId, String>>,
    first: usize,
}

// Holding the snapshot forces even a late append to use a new allocation.
impl PartialEq for Completed {
    fn eq(&self, other: &Self) -> bool {
        self.first == other.first && Arc::ptr_eq(&self.messages, &other.messages)
    }
}

impl Eq for Completed {}

/// A new turn retires the copyable answer, but only a completed turn advances this boundary.
struct HistoryEnd(Anchor);

pub(super) fn clear(ed: &mut ned_core::Editor, b: BufferId) {
    if let Some(buf) = ed.buffers.get_mut(b) {
        buf.ext.remove::<Completed>();
        buf.ext.remove::<HistoryEnd>();
    }
}

pub(super) fn complete(cx: &mut Cx<'_>, id: SessionId) {
    let ed = cx.editor();
    let Some(b) = session::buffer_of(ed, id) else {
        return;
    };
    let Some((end, _)) = buffer::parts(ed, b) else {
        return;
    };
    if let Some(link) = hub::acp_ref(ed, id) {
        let completed = link.reply.snapshot();
        if let Some(buf) = ed.buffers.get_mut(b) {
            let anchor = buf.derived().anchors.hold(end, Gravity::Left);
            buf.ext.insert(HistoryEnd(anchor));
            buf.ext.insert(completed);
        }
    }
}

pub(super) fn reconnect(cx: &mut Cx<'_>, id: SessionId, b: BufferId, loaded: bool) {
    let ed = cx.editor();
    let Some((end, _)) = buffer::parts(ed, b) else {
        return;
    };
    let Some(buf) = ed.buffers.get(b) else { return };
    let keep = buf
        .ext
        .get::<HistoryEnd>()
        .and_then(|at| buf.anchors().pos(at.0.id()))
        .unwrap_or(0);
    if let Some(answer) = buf.ext.get::<Completed>() {
        let (messages, first) = (Arc::clone(&answer.messages), answer.first);
        if let Some(link) = hub::acp_link(ed, id) {
            link.reply.messages = messages;
            link.reply.after_tool = first;
            link.reply.complete = true;
        }
    } else if !loaded {
        return;
    }
    if keep < end
        && let Some(buf) = ed.buffers.get_mut(b)
    {
        // Deleting the text alone would leave empty entries at the end of the last answer.
        if keep == 0 {
            buf.items.retire();
        } else if let Some(first) = buf.items.next_after(keep - 1, |_, _| true) {
            let keys: Vec<_> = std::iter::once(first)
                .chain(buf.items.iter_after(first).map(|(key, _, _)| key))
                .collect();
            ned_base::defer_drop(buf.items.remove_many(&keys));
        }
        buffer::write(cx, b, keep..end, "", buffer::Style::Plain);
    }
}

impl Reply {
    pub(crate) fn completed(&self) -> Option<Completed> {
        self.complete.then(|| self.snapshot())
    }

    fn snapshot(&self) -> Completed {
        Completed {
            messages: Arc::clone(&self.messages),
            first: self.after_tool,
        }
    }

    pub(super) fn replay(&mut self, history: &Mirror) -> Option<String> {
        let mut prompt = None;
        for (id, entry) in history.entries() {
            self.add(id, entry, true);
            if let Entry::Message(message) = entry
                && message.role == Role::User
            {
                prompt = message.blocks.iter().find_map(|block| match block {
                    Block::Text(text) => Some(buffer::shown(&crate::resume::short_title(text))),
                    _ => None,
                });
            }
        }
        self.complete = true;
        prompt
    }

    fn add(&mut self, id: EntryId, entry: &Entry, replay: bool) {
        if matches!(entry, Entry::ToolCall(_)) {
            self.after_tool = self.messages.len();
            return;
        }
        let Entry::Message(message) = entry else { return };
        if message.role == Role::Agent {
            let text = Arc::make_mut(&mut self.messages).entry(id).or_default();
            for (index, block) in message.blocks.iter().enumerate() {
                if index != 0 {
                    text.push('\n');
                }
                text.push_str(&render::block_text(block));
            }
        } else if replay && message.role == Role::User {
            *self = Self::default();
        }
    }

    fn apply(&mut self, change: &Change, replay: bool) {
        match change {
            Change::Added(id, entry) => self.add(*id, entry, replay),
            Change::Appended { id, text } => {
                if let Some(message) = Arc::make_mut(&mut self.messages).get_mut(id) {
                    message.push_str(text);
                }
            }
            Change::Pushed { id, block } => {
                if let Some(message) = Arc::make_mut(&mut self.messages).get_mut(id) {
                    message.push('\n');
                    message.push_str(&render::block_text(block));
                }
            }
            _ => {}
        }
    }
}

/// An adapter may finish a message after ending its turn. Only a continuation
/// of a known reply can still contribute text.
pub(super) fn observe(cx: &mut Cx<'_>, id: SessionId, delta: &Delta) {
    let Some(link) = hub::acp_link(cx.editor(), id) else {
        return;
    };
    let opening = matches!(link.phase, Phase::Starting | Phase::LoggingIn);
    match delta {
        Delta::TurnStarted { .. } => {
            link.reply = Reply::default();
            if let Some(b) = session::buffer_of(cx.editor(), id)
                && let Some(buf) = cx.editor().buffers.get_mut(b)
            {
                buf.ext.remove::<Completed>();
            }
        }
        Delta::TurnEnded(end) => {
            link.reply.complete = matches!(end, TurnEnd::Stopped(Stop::EndTurn));
        }
        Delta::Thread(change) if link.turn.as_ref().is_some_and(|t| t.undelivered.is_none()) || opening => {
            link.reply.apply(change, opening);
        }
        Delta::Thread(change @ (Change::Appended { id: entry, .. } | Change::Pushed { id: entry, .. }))
            if link.reply.complete && link.reply.messages.contains_key(entry) =>
        {
            link.reply.apply(change, false);
            complete(cx, id);
        }
        Delta::Info(info) => {
            // Codex also sends status-only updates. Only an explicit null clears the title.
            let Some(title) = info.title.as_opt_deref() else {
                return;
            };
            let title = title.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
                let short: String = s.chars().take(list::TASK_CHARS).collect();
                Arc::from(buffer::first_line(&short))
            });
            if link.title != title {
                link.title = title.clone();
                super::sessions::remember_title(cx.editor(), id, title);
                list_buffer::changed(cx);
                ned_core::buffer::state::state_changed(cx);
            }
        }
        _ => {}
    }
}

/// Never fall back to copying the prompt or status line.
pub(crate) async fn read(core: &AsyncCx, id: SessionId) -> Result<Arc<str>, CmdError> {
    let answer = core.read(|r| {
        let ed = r.editor();
        let session = hub::session_ref(ed, id).ok_or_else(hub::gone)?;
        detect::check_idle(session.state, &session.name(ed))?;
        let link = hub::acp_ref(ed, id).ok_or_else(hub::gone)?;
        let answer = link.reply.snapshot();
        if !link.reply.complete
            || link.turn.is_some()
            || matches!(link.phase, Phase::Starting | Phase::LoggingIn)
            || answer.messages.values().skip(answer.first).all(String::is_empty)
        {
            return Err(CmdError::user("The agent has no reply yet"));
        }
        Ok(answer)
    })??;
    core.services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            text(&answer.messages, answer.first)
        })
        .await
        .map_err(CmdError::from)
}

/// Escape bare carriage returns but preserve CRLF, even when split across chunks.
fn text(messages: &IndexMap<EntryId, String>, first: usize) -> Arc<str> {
    let mut reply = String::with_capacity(messages.values().skip(first).map(String::len).sum());
    for message in messages.values().skip(first).filter(|s| !s.is_empty()) {
        if !reply.is_empty() && !reply.ends_with("\n\n") {
            if !reply.ends_with('\n') {
                reply.push('\n');
            }
            reply.push('\n');
        }
        let mut chars = message.chars().peekable();
        while let Some(c) = chars.next() {
            let layout = matches!(c, '\n' | '\t') || (c == '\r' && chars.peek() == Some(&'\n'));
            if !layout && ned_core::link::hidden_control(c) {
                reply.extend(c.escape_unicode());
            } else {
                reply.push(c);
            }
        }
    }
    Arc::from(reply)
}
