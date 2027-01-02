// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Accepting a completion edits the prompt. The command runs only when the user sends it.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use agent_client_protocol_schema::v1::AvailableCommand;
use ned_base::{BufferId, InvocationId, Pos, SessionId, ViewId};
use ned_complete::inbuffer::{self, Acceptance, CompletionProvider, CompletionRequest, popup, trigger};
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, deliver};
use ned_core::command::{ArgValue, CmdResult, CommandDef, Invocation, InvocationObserver, kbd_macro};
use ned_core::prompt::{Asker, ask_about_buffer};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx, Editor};

use super::session::{self, Phase};
use super::{buffer, draft, options, sessions, status};
use crate::{composer, hub};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Local {
    Fresh,
    Model,
    Quit,
}

const LOCAL: [(&str, Local, &str); 4] = [
    ("/clear", Local::Fresh, "ned · Start a fresh conversation"),
    ("/new", Local::Fresh, "ned · Start a fresh conversation"),
    (
        "/model",
        Local::Model,
        "ned · Choose a model and reasoning effort",
    ),
    (
        "/quit",
        Local::Quit,
        "ned · End the agent and keep the conversation",
    ),
];

#[derive(Default)]
pub(super) struct Commands {
    slash: Vec<Candidate>,
    skills: Vec<Candidate>,
    waiting: Option<(ViewId, usize, u64)>,
}

/// A stopped thread can still complete /clear and /new without a connection.
#[derive(Default)]
struct Before(Option<(InvocationId, String)>);

fn same(a: &[Candidate], b: &[Candidate]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.text == b.text && a.annotation == b.annotation)
}

fn candidates(ed: &Editor, b: BufferId, prefix: char) -> CandidateBatch {
    let mut matches = rows(ed, b, prefix).to_vec();
    if prefix == '/' {
        let running = sessions::running(ed, b);
        for (name, command, description) in LOCAL {
            if (running || command == Local::Fresh) && local(ed, b, name).is_some() {
                matches.push(Candidate::new(name).with_key(name).with_annotation(description));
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

/// Exact, standalone commands only. An adapter's own commands take precedence.
pub(super) fn local(ed: &Editor, b: BufferId, text: &str) -> Option<Local> {
    let (_, command, _) = LOCAL.iter().find(|(name, _, _)| *name == text)?;
    (!rows(ed, b, '/').iter().any(|row| row.text.as_ref() == text)).then_some(*command)
}

impl Local {
    pub(super) async fn run(self, core: &AsyncCx, inv: &Invocation, text: &str) -> CmdResult {
        let b = inv.buffer;
        if self == Self::Fresh {
            return sessions::start_fresh(core, inv, Some(text)).await;
        }
        let (id, conn) = core
            .read(|r| {
                let id = hub::session_in(r.editor(), b)?;
                Some((id, session::recipient(r.editor(), id)?.conn))
            })?
            .ok_or_else(session::disconnected)?;
        let asker = Asker::of(inv);
        let model = if self == Self::Model {
            Some(options::pick_model(core, id, asker).await?)
        } else {
            if ask_about_buffer(core, asker, b, hub::kill_question).await? != ArgValue::Bool(true) {
                return Ok(());
            }
            None
        };
        let followup = core.update(|cx| {
            let ed = cx.editor();
            if hub::session_in(ed, b) != Some(id)
                || session::recipient(ed, id).is_none_or(|link| link.conn != conn)
                || buffer::prompt(ed, b).as_deref() != Some(text)
                || local(ed, b, text.trim()) != Some(self)
            {
                return Err(CmdError::user("The conversation changed. Try again."));
            }
            composer::check_clear(ed, b)?;
            let reply = model.map(|model| model.apply(cx, id)).transpose()?;
            // Remove only the command. Keep attachments for the user's next message.
            composer::rewrite(cx, b, "")?;
            status::refresh_thread(cx, b);
            ned_core::session::record::changed(cx);
            if self == Self::Quit {
                session::quit(cx, id);
            }
            Ok(reply)
        })??;
        if let Some(reply) = followup {
            options::pick_effort(core, inv, id, conn, reply).await?;
        }
        Ok(())
    }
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
        if name.trim_start_matches('/').is_empty()
            || name == "$"
            || name.chars().any(char::is_whitespace)
            || buffer::shown(&name) != name
        {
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
        suggest(cx, b, false);
    }
}

struct AgentCommands;

const PROVIDER: &str = "agent-commands";

/// Avoid scanning the transcript or the rest of a long prompt on every keystroke.
fn word(ed: &Editor, b: BufferId) -> Option<(char, Range<Pos>)> {
    let (_, start) = buffer::boundaries(ed, b)?;
    let text = ed.buffers.get(b)?.text();
    let sigil = text.chunks(start..text.len()).next()?.chars().next()?;
    if !matches!(sigil, '/' | '$') {
        return None;
    }
    Some((sigil, start..word_end(text, start + 1)))
}

fn word_end(text: &ned_text::Text, from: Pos) -> Pos {
    from + text
        .chunks(from..text.len())
        .flat_map(str::chars)
        .take_while(|c| !c.is_whitespace())
        .map(char::len_utf8)
        .sum::<usize>()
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
        let (_, mut range) = word(ed, req.buffer).ok_or(CmdError::Cancelled)?;
        let b = ed.buffers.get(req.buffer).ok_or(CmdError::Cancelled)?;
        // M-SPC splits the command at point. Replace the filter and the
        // original command suffix, leaving the arguments after it alone.
        if req.filter_len() > 0 {
            if req.pos.checked_sub(req.filter_len()) != Some(range.end) {
                return Err(CmdError::Cancelled);
            }
            range.end = word_end(b.text(), req.pos);
        }
        let mut req = req.clone();
        req.version = b.version();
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
        // An open popup follows edits itself. Its acceptance must not trigger another popup.
        if popup::active_provider(ed, b, PROVIDER) {
            return;
        }
        ed.flush(b);
        let before = word(ed, b)
            .and_then(|(_, range)| ed.buffers.get(b).map(|buf| buf.text().slice(range).to_string()))
            .unwrap_or_default();
        if let Some(buf) = ed.buffers.get_mut(b) {
            buf.ext.get_or_default::<Before>().0 = Some((inv.id, before));
        }
    }

    fn end(&self, cx: &mut Cx<'_>, inv: &Invocation, _: &CommandDef, depth: usize, result: &CmdResult) {
        let ed = cx.editor();
        let b = inv.buffer;
        if depth != 1 || result.is_err() || buffer::thread(ed, b).is_none() {
            return;
        }
        let Some(buf) = ed.buffers.get_mut(b) else { return };
        let Some((_, before)) = buf
            .ext
            .get_or_default::<Before>()
            .0
            .take_if(|(key, _)| *key == inv.id)
        else {
            return;
        };
        ed.flush(b);
        if let Some((_, range)) = word(ed, b)
            && let Some(buf) = ed.buffers.get(b)
            && buf.text().slice(range).to_cow() != before
        {
            suggest(cx, b, true);
        }
    }
}

fn suggest(cx: &mut Cx<'_>, b: BufferId, just_typed: bool) {
    let quit = cx.services().interrupt.quit.get();
    let ed = cx.editor();
    let id = hub::session_in(ed, b);
    let waiting = id.and_then(|id| hub::acp_link(ed, id)?.commands.waiting.take());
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
    // M-SPC leaves point in a filter beyond the command word. The open
    // provider owns that filter and keeps the highlighted command by key.
    if !just_typed && popup::active_provider(ed, b, PROVIDER) {
        if let Some((prefix, _)) = word(ed, b) {
            let batch = candidates(ed, b, prefix);
            popup::replace_candidates(cx, b, PROVIDER, batch);
        }
        return;
    }
    let pos = window.sels.primary().head;
    let Some((prefix, word)) = at(ed, b, pos) else {
        return;
    };
    let here = (view, word.len(), quit);
    if !just_typed && waiting != Some(here) {
        return;
    }
    if prefix != '/' && rows(ed, b, prefix).is_empty() {
        if let Some(link) = id.and_then(|id| hub::acp_link(ed, id)) {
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
