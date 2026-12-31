// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Accepting a completion edits the prompt. The command runs only when the user sends it.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use agent_client_protocol_schema::v1::AvailableCommand;
use ned_base::{BufferId, InvocationId, Pos, SessionId, ViewId};
use ned_complete::inbuffer::{self, Acceptance, CompletionProvider, CompletionRequest, popup, trigger};
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, deliver};
use ned_core::command::{CmdResult, CommandDef, Invocation, InvocationObserver, kbd_macro};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdError, Cx, Editor};

use super::session::{self, Phase};
use super::{buffer, draft};
use crate::hub;

const FRESH: [&str; 2] = ["/clear", "/new"];

#[derive(Default)]
pub(super) struct Commands {
    slash: Vec<Candidate>,
    skills: Vec<Candidate>,
    before: Option<(InvocationId, String)>,
    waiting: Option<(ViewId, usize, u64)>,
}

fn same(a: &[Candidate], b: &[Candidate]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.text == b.text && a.annotation == b.annotation)
}

fn candidates(ed: &Editor, b: BufferId, prefix: char) -> CandidateBatch {
    let mut matches = rows(ed, b, prefix).to_vec();
    if prefix == '/' {
        for name in FRESH {
            if starts_fresh(ed, b, name) {
                matches.push(
                    Candidate::new(name)
                        .with_key(name)
                        .with_annotation("ned · Start a fresh conversation"),
                );
            }
        }
    }
    CandidateBatch(matches)
}

fn rows(ed: &Editor, b: BufferId, prefix: char) -> &[Candidate] {
    let Some(link) = hub::session_in(ed, b).and_then(|id| hub::acp_ref(ed, id)) else {
        return &[];
    };
    if link.phase == Phase::Ended {
        &[]
    } else if prefix == '/' {
        &link.commands.slash
    } else {
        &link.commands.skills
    }
}

pub(super) fn starts_fresh(ed: &Editor, b: BufferId, text: &str) -> bool {
    FRESH.contains(&text) && !rows(ed, b, '/').iter().any(|row| row.text.as_ref() == text)
}

/// Replace the list even during a turn. A user may have started typing before the first list arrived.
pub(super) fn update(cx: &mut Cx<'_>, id: SessionId, commands: Vec<AvailableCommand>) {
    let ed = cx.editor();
    let Some(link) = hub::acp_link(ed, id) else {
        return;
    };
    let label = buffer::first_line(&link.adapter.label);
    let mut next = Commands::default();
    for command in commands {
        let name = command.name;
        if name.is_empty() || name.chars().any(char::is_whitespace) || buffer::shown(&name) != name {
            continue;
        }
        let description = buffer::first_line(&command.description);
        let row = |text: String| {
            let text: Arc<str> = text.into();
            Candidate::new(Arc::clone(&text))
                .with_key(text)
                .with_annotation(format!("{label} · {description}"))
        };
        if name.starts_with('$') {
            next.skills.push(row(name));
        } else {
            next.slash.push(row(format!("/{}", name.trim_start_matches('/'))));
        }
    }
    if same(&next.slash, &link.commands.slash) && same(&next.skills, &link.commands.skills) {
        return;
    }
    link.commands.slash = next.slash;
    link.commands.skills = next.skills;
    if let Some(b) = session::buffer_of(ed, id) {
        suggest(cx, b, id, false);
    }
}

struct AgentCommands;

const PROVIDER: &str = "agent-commands";

/// Avoid scanning the transcript or the rest of a long prompt on every keystroke.
fn word(ed: &Editor, b: BufferId) -> Option<(char, Range<Pos>)> {
    let (_, start) = buffer::boundaries(ed, b)?;
    let text = ed.buffers.get(b)?.text();
    let mut chars = text.chunks(start..text.len()).flat_map(str::chars);
    let sigil = chars.next()?;
    if !matches!(sigil, '/' | '$') {
        return None;
    }
    let len: usize = chars.take_while(|c| !c.is_whitespace()).map(char::len_utf8).sum();
    Some((sigil, start..start + 1 + len))
}

/// Match up to point. Acceptance also replaces the rest of the word.
fn at(ed: &Editor, b: BufferId, pos: Pos) -> Option<(char, Range<Pos>)> {
    let (sigil, range) = word(ed, b)?;
    (range.start < pos && pos <= range.end).then_some((sigil, range.start..pos))
}

impl CompletionProvider for AgentCommands {
    fn takes_return(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        PROVIDER
    }

    fn applies(&self, ed: &Editor, b: BufferId) -> bool {
        buffer::thread(ed, b).is_some()
    }

    fn bounds(&self, ed: &Editor, b: BufferId, pos: Pos) -> Option<Range<Pos>> {
        at(ed, b, pos).map(|(_, bounds)| bounds)
    }

    fn complete(&self, cx: &mut Cx<'_>, req: CompletionRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let ed = cx.editor();
        if let Some((prefix, _)) = at(ed, req.buffer, req.pos) {
            let batch = candidates(ed, req.buffer, prefix);
            deliver(cx, sink, batch);
        }
        Ok(())
    }

    fn accept(
        &self,
        cx: &mut Cx<'_>,
        req: &CompletionRequest,
        candidate: &Candidate,
    ) -> Result<Acceptance, CmdError> {
        let ed = cx.editor();
        ed.flush(req.buffer);
        let (_, range) = word(ed, req.buffer).ok_or(CmdError::Cancelled)?;
        let mut req = req.clone();
        req.version = ed.buffers.get(req.buffer).ok_or(CmdError::Cancelled)?.version();
        req.prefix = range;
        inbuffer::insert_candidate(cx, &req, candidate)?;
        Ok(Acceptance::Done)
    }
}

impl InvocationObserver for AgentCommands {
    fn begin(&self, cx: &mut Cx<'_>, inv: &Invocation, _: &CommandDef, depth: usize) {
        let ed = cx.editor();
        let b = inv.buffer;
        if depth != 1 || buffer::thread(ed, b).is_none() {
            return;
        }
        let Some(id) = hub::session_in(ed, b) else { return };
        // An open popup follows edits itself. Its acceptance must not trigger another popup.
        if popup::active_provider(ed, b, PROVIDER) {
            return;
        }
        ed.flush(b);
        let before = word(ed, b)
            .and_then(|(_, range)| ed.buffers.get(b).map(|buf| buf.text().slice(range).to_string()))
            .unwrap_or_default();
        if let Some(link) = hub::acp_link(ed, id) {
            link.commands.before = Some((inv.id, before));
        }
    }

    fn end(&self, cx: &mut Cx<'_>, inv: &Invocation, _: &CommandDef, depth: usize, result: &CmdResult) {
        let ed = cx.editor();
        let b = inv.buffer;
        if depth != 1 || result.is_err() || buffer::thread(ed, b).is_none() {
            return;
        }
        let Some(id) = hub::session_in(ed, b) else { return };
        let Some(link) = hub::acp_link(ed, id) else { return };
        let Some((_, before)) = link.commands.before.take_if(|(key, _)| *key == inv.id) else {
            return;
        };
        ed.flush(b);
        if let Some((_, range)) = word(ed, b)
            && let Some(buf) = ed.buffers.get(b)
            && buf.text().slice(range).to_cow() != before
        {
            suggest(cx, b, id, true);
        }
    }
}

fn suggest(cx: &mut Cx<'_>, b: BufferId, id: SessionId, just_typed: bool) {
    let quit = cx.services().interrupt.quit.get();
    let ed = cx.editor();
    let Some(link) = hub::acp_link(ed, id) else { return };
    let waiting = link.commands.waiting.take();
    if kbd_macro::recording(ed) || kbd_macro::replay_pending(ed) {
        return;
    }
    ed.flush(b);
    // Neither a restoration nor a late command list is typing in this draft.
    if draft::returned(ed, b).is_some() {
        return;
    }
    let Some(frame) = ed.focused_frame() else { return };
    let Some(view) = ed.focused_view(frame) else {
        return;
    };
    let Some(window) = ed.views.get(view).filter(|v| v.buffer == b) else {
        return;
    };
    let pos = window.sels.primary().head;
    let Some((prefix, word)) = at(ed, b, pos) else {
        return;
    };
    let here = (view, word.len(), quit);
    if !just_typed && waiting != Some(here) {
        let batch = candidates(ed, b, prefix);
        popup::replace_candidates(cx, b, PROVIDER, batch);
    } else if prefix != '/' && rows(ed, b, prefix).is_empty() {
        if let Some(link) = hub::acp_link(ed, id) {
            link.commands.waiting = Some(here);
        }
    } else {
        trigger::suggest(cx, frame, view, b, PROVIDER);
    }
}

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let provider = Rc::new(AgentCommands);
    reg.invocation_observer(provider.clone());
    inbuffer::define_provider(reg, inbuffer::providers::PATH_PRIORITY + 1, provider)
}
