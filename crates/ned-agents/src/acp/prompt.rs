// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Typed follow-ups share one queue slot. Scripted prompts stay separate so callers can
//! withdraw them or wait for delivery.

use std::path::Path;
use std::sync::Arc;

use agent_client_protocol_schema::v1::{
    ContentBlock, EmbeddedResource, EmbeddedResourceResource, ResourceLink, TextResourceContents,
};
use ned_acp::conn::Command;
use ned_base::{BufferId, CancelToken, SessionId, ViewId};
use ned_core::command::{CmdResult, Invocation};
use ned_core::keymap::describe::KeyNames;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_text::SelectionSet;
use tokio::sync::oneshot;

use super::images::Attachment;
use super::session::{self, Phase};
use super::{buffer, checkpoint, commands, draft, status};
use crate::api::AgentError;
use crate::context::{self, Context};
use crate::session::AgentState;
use crate::{composer, hub};

const LABEL_CHARS: usize = 60;

pub(crate) struct Waiter {
    pub(crate) until: Vec<AgentState>,
    pub(crate) done: oneshot::Sender<Result<AgentState, AgentError>>,
}

type Delivered = Result<(), AgentError>;

struct Caller {
    cancel: CancelToken,
    sent: oneshot::Sender<Delivered>,
    waiter: Option<Waiter>,
}

pub(crate) struct Queued {
    pub(crate) text: Arc<str>,
    pub(super) attached: Vec<Attachment>,
    caller: Option<Caller>,
}

impl Queued {
    pub(super) fn typed(&self) -> bool {
        self.caller.is_none()
    }

    /// A script owns its instruction, but its attachments came from the editor.
    pub(super) fn draft(&self) -> draft::Draft {
        draft::Draft {
            text: if self.typed() {
                self.text.to_string()
            } else {
                String::new()
            },
            attached: self.attached.clone(),
        }
    }
}

pub(crate) struct Sent {
    pub(crate) queued: bool,
    pub(crate) delivered: oneshot::Receiver<Delivered>,
}

/// Refresh status after clearing the submitted draft so the stop key reflects the new state.
///
/// # Errors
///
/// [`AgentError::NotRunning`] if the session ended. A busy queue or missing mode choice returns
/// [`AgentError::Cmd`] and leaves the attachments in place.
pub(crate) fn send(
    cx: &mut Cx<'_>,
    id: SessionId,
    text: &str,
    cancel: CancelToken,
    waiter: Option<Waiter>,
) -> Result<Sent, AgentError> {
    let (sent, delivered) = oneshot::channel();
    let queued = submit(cx, id, text, Some(Caller { cancel, sent, waiter }))?;
    Ok(Sent { queued, delivered })
}

fn submit(cx: &mut Cx<'_>, id: SessionId, text: &str, caller: Option<Caller>) -> Result<bool, AgentError> {
    let ed = cx.editor();
    let name = hub::name_of(ed, id).ok_or(AgentError::NotRunning)?;
    let link = session::recipient(ed, id).ok_or(AgentError::NotRunning)?;
    let b = session::buffer_of(ed, id).ok_or(AgentError::NotRunning)?;
    if context::attaching(ed, b) {
        return Err(CmdError::user("A picture is still attaching. Send again when it finishes.").into());
    }
    let ready = link.phase == Phase::Ready && link.turn.is_none() && link.changing.is_none();
    if ready {
        check_mode(ed, id)?;
    }
    if let Some(next) = &link.next
        && (caller.is_some() || next.caller.is_some())
    {
        return Err(AgentError::Cmd(CmdError::user(format!(
            "{name} has a queued prompt already"
        ))));
    }
    let deferred = link.phase == Phase::Ready && link.turn.is_none();
    // Clearing a typed prompt starts a new undo node. Keep its attachments on the old one.
    let attached = if caller.is_none() {
        context::attached(ed, b).to_vec()
    } else {
        context::take_attachments(ed, b)
    };
    let next = Queued {
        text: Arc::from(text),
        attached,
        caller,
    };
    hub::touch(ed, id);
    if ready {
        checkpoint::start(cx, id, next);
    } else {
        let link = hub::acp_link(ed, id).ok_or(AgentError::NotRunning)?;
        if let Some(waiting) = &mut link.next {
            if !next.text.is_empty() {
                waiting.text = if waiting.text.is_empty() {
                    next.text
                } else {
                    format!("{}\n\n{}", waiting.text, next.text).into()
                };
            }
            waiting.attached.extend(next.attached);
        } else {
            link.next = Some(next);
        }
        if deferred {
            session::report(cx, id, AgentState::Working, None);
        }
    }
    ned_core::session::record::changed(cx);
    status::refresh(cx, id);
    Ok(!ready)
}

fn check_mode(ed: &Editor, id: SessionId) -> CmdResult {
    let link = hub::acp_ref(ed, id).ok_or_else(hub::gone)?;
    if link.mode_warning.is_some() {
        let key = KeyNames::here(ed).key("agents.change_setting");
        return Err(CmdError::UserLiteral(
            format!("choose a mode with {key} first").into(),
        ));
    }
    Ok(())
}

fn deliver(ed: &Editor, id: SessionId) -> CmdResult {
    let link = hub::acp_ref(ed, id).ok_or_else(hub::gone)?;
    let next = link
        .turn
        .as_ref()
        .and_then(|t| t.undelivered.as_ref())
        .ok_or_else(hub::gone)?;
    let caps = link.started.as_ref().map(|s| &s.capabilities.prompt_capabilities);
    let embedded = caps.is_some_and(|c| c.embedded_context);
    let images = caps.is_some_and(|c| c.image);
    let mut prompt: Vec<ContentBlock> = next
        .attached
        .iter()
        .flat_map(|a| blocks(a, embedded, images))
        .collect();
    if !next.text.is_empty() || prompt.is_empty() {
        prompt.push(ContentBlock::from(&*next.text));
    }
    let label = next.text.lines().next().unwrap_or_default();
    let command = Command::Prompt {
        blocks: prompt,
        label: label.chars().take(LABEL_CHARS).collect(),
    };
    session::send(ed, id, command)
}

pub(super) fn release(cx: &mut Cx<'_>, id: SessionId) {
    if let Err(err) = deliver(cx.editor(), id) {
        let label = session::label_of(cx.editor(), id);
        session::failed(cx, id, &label, err.to_string());
    }
    status::refresh(cx, id);
}

pub(super) fn delivered(cx: &mut Cx<'_>, id: SessionId, next: Queued) {
    hub::begin_acp_turn(cx.editor(), id);
    crate::list::note_prompt(cx, id, &next.text);
    if let Some(caller) = next.caller {
        if let Some(turn) = hub::acp_link(cx.editor(), id).and_then(|link| link.turn.as_mut()) {
            turn.waiter = caller.waiter;
        }
        let _ = caller.sent.send(Ok(()));
    } else if let Some(name) = hub::name_of(cx.editor(), id) {
        cx.editor().message_literal(format!("→ {name}: prompt sent"));
    }
    ned_core::session::record::changed(cx);
}

/// Withdraw only the prompt still awaited by the cancelled Lua task.
pub(crate) fn discard(cx: &mut Cx<'_>, id: SessionId, cancel: &CancelToken) {
    let waiting = |next: &Queued| {
        next.caller
            .as_ref()
            .is_some_and(|caller| caller.cancel.same(cancel))
    };
    if let Some(link) = hub::acp_link(cx.editor(), id)
        && let Some(next) = link.next.take_if(|next| waiting(next))
    {
        let idle = link.phase == Phase::Ready && link.turn.is_none();
        return_attachments(cx, id, &next);
        if idle {
            session::report(cx, id, AgentState::Idle, None);
        }
        status::refresh(cx, id);
    } else if checkpoint::pending(cx.editor(), id).is_some_and(waiting)
        && let Some(next) = checkpoint::withdraw(cx, id)
    {
        return_attachments(cx, id, &next);
        if !send_next(cx, id) {
            session::report(cx, id, AgentState::Idle, None);
        }
        status::refresh(cx, id);
    }
}

/// While a queued prompt waits for a setting, reporting the previous turn's result would
/// make the session look idle.
pub(crate) fn send_next(cx: &mut Cx<'_>, id: SessionId) -> bool {
    if hub::was_killed(cx.editor(), id) {
        return false;
    }
    let Some(link) = hub::acp_link(cx.editor(), id) else {
        return false;
    };
    if link.turn.is_some() {
        return false;
    }
    if link.changing.is_some() && link.next.is_some() {
        session::report(cx, id, AgentState::Working, None);
        return true;
    }
    let Some(next) = link.next.take() else {
        return false;
    };
    if link.mode_warning.is_some() && next.typed() {
        if !restore(cx, id, &next) {
            recover(cx, id, next);
        }
        return false;
    }
    match check_mode(cx.editor(), id) {
        Ok(()) => checkpoint::start(cx, id, next),
        Err(err) => {
            let why = buffer::shown(&err.to_string());
            dropped(cx, id, next, &why);
            session::report(cx, id, AgentState::Error, Some(why));
        }
    }
    true
}

/// Return a waiting prompt without replacing a newer draft or its attachments.
fn restore(cx: &mut Cx<'_>, id: SessionId, next: &Queued) -> bool {
    let Some(b) = session::buffer_of(cx.editor(), id) else {
        return false;
    };
    buffer::prompt(cx.editor(), b).is_some_and(|text| text.is_empty())
        && cx
            .editor()
            .buffers
            .get(b)
            .and_then(draft::prompt)
            .is_none_or(|p| p.walk.is_none())
        && context::attached(cx.editor(), b).is_empty()
        && !context::attaching(cx.editor(), b)
        && composer::give_back(cx, b, next.draft()).is_ok()
}

fn return_attachments(cx: &mut Cx<'_>, id: SessionId, next: &Queued) {
    if next.attached.is_empty() {
        return;
    }
    if !restore(cx, id, next)
        && let Some(b) = session::buffer_of(cx.editor(), id)
    {
        draft::recover(cx.editor(), b, String::new(), next.attached.clone());
        recall_hint(cx, id, "\\[composer.previous] recalls unsent attachments.");
    }
    ned_core::session::record::changed(cx);
}

pub(super) fn cancel_next(cx: &mut Cx<'_>, id: SessionId, why: &str) {
    if let Some(next) = hub::acp_link(cx.editor(), id).and_then(|link| link.next.take())
        && (!next.typed() || !restore(cx, id, &next))
    {
        dropped(cx, id, next, why);
    }
}

pub(crate) fn drop_next(cx: &mut Cx<'_>, id: SessionId, why: &str) {
    if let Some(next) = hub::acp_link(cx.editor(), id).and_then(|link| link.next.take()) {
        dropped(cx, id, next, why);
    }
}

fn recover(cx: &mut Cx<'_>, id: SessionId, next: Queued) {
    if let Some(b) = session::buffer_of(cx.editor(), id) {
        draft::recover(cx.editor(), b, next.text.to_string(), next.attached);
        ned_core::session::record::changed(cx);
    }
}

pub(super) fn dropped(cx: &mut Cx<'_>, id: SessionId, next: Queued, why: &str) {
    let text = format!("Queued prompt not sent: {why}.");
    session::note(cx, id, &text);
    if !next.typed() {
        return_attachments(cx, id, &next);
    }
    if let Some(caller) = next.caller {
        let error = || AgentError::Cmd(CmdError::user(text.clone()));
        let _ = caller.sent.send(Err(error()));
        if let Some(waiter) = caller.waiter {
            let _ = waiter.done.send(Err(error()));
        }
    } else {
        recover(cx, id, next);
        recall_hint(cx, id, "\\[composer.previous] brings it back.");
    }
}

fn recall_hint(cx: &mut Cx<'_>, id: SessionId, text: &str) {
    let ed = cx.editor();
    let Some(b) = session::buffer_of(ed, id) else {
        return;
    };
    if hub::acp_ref(ed, id).is_some_and(|link| link.next.is_none())
        && ed
            .buffers
            .get(b)
            .and_then(draft::prompt)
            .is_none_or(|p| p.walk.is_none())
    {
        buffer::hint(cx, b, text);
    }
}

/// Interpret ned's slash commands only in prompts the user submits from the buffer.
pub(crate) async fn send_typed(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let b = inv.buffer;
    let text = core
        .update(|cx| buffer::prompt(cx.editor(), b))?
        .ok_or_else(hub::gone)?;
    if let Some(command) = core.read(|r| commands::local(r.editor(), b, text.trim()))? {
        return command.run(core, inv, &text).await;
    }
    core.update(|cx| submit_typed(cx, b, &text))?
}

fn submit_typed(cx: &mut Cx<'_>, b: BufferId, text: &str) -> CmdResult {
    let ed = cx.editor();
    if text.trim().is_empty()
        && !context::attaching(ed, b)
        && !context::attached(ed, b).iter().any(Attachment::has_picture)
    {
        return Ok(());
    }
    let id = hub::session_in(ed, b)
        .filter(|&id| session::recipient(ed, id).is_some())
        .ok_or_else(session::disconnected)?;
    composer::check_clear(ed, b)?;
    let queued = submit(cx, id, text, None).map_err(AgentError::cmd)?;
    let ed = cx.editor();
    let waiting = hub::acp_ref(ed, id)
        .and_then(|link| link.next.as_ref())
        .map(|next| Arc::clone(&next.text));
    let text = waiting.as_deref().unwrap_or(text);
    if !text.is_empty()
        && let Some(kind) = buffer::thread(ed, b).map(|thread| Arc::clone(&thread.kind))
    {
        composer::remember(ed, kind, text);
    }
    composer::clear(cx, b)?;
    if queued {
        let ed = cx.editor();
        let name = hub::name_of(ed, id).unwrap_or_default();
        let login = hub::acp_ref(ed, id)
            .is_some_and(|link| matches!(link.phase, Phase::LoggingIn | Phase::LoginTerminal(_)));
        // A login may outlast this draft. Its local stop key becomes Discard on typing.
        if login {
            ed.message_literal(format!("→ {name}: prompt queued"));
        } else {
            let stop = KeyNames::new(ed, b).key("agents.cancel");
            ed.message_literal(format!("→ {name}: prompt queued ({stop} to stop)"));
        }
    }
    Ok(())
}

/// Put point in the prompt, remembering it for the first visit to a hidden thread.
///
/// # Errors
///
/// [`CmdError::User`] when the insert state cannot be entered.
pub(crate) fn go_to(cx: &mut Cx<'_>, b: BufferId) -> CmdResult {
    let view = ned_core::list::target::selected_window(cx.editor());
    go_to_in(cx, b, view)
}

/// Live may have selected a window in a frame that has yet to gain focus.
pub(crate) fn go_to_in(cx: &mut Cx<'_>, b: BufferId, views: impl IntoIterator<Item = ViewId>) -> CmdResult {
    let ed = cx.editor();
    ed.flush(b);
    let end = ed.buffers.get(b).map_or(0, |buffer| buffer.text().len());
    for id in views {
        if let Some(view) = ed.views.get_mut(id).filter(|v| v.buffer == b) {
            view.sels = SelectionSet::new(end);
        }
    }
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.last_sels.get_or_insert_with(|| SelectionSet::new(end));
    }
    composer::type_in(cx, b)
}

/// Without `embeddedContext`, send the text alongside the link so unsaved edits reach the agent.
fn blocks(attachment: &Attachment, embedded: bool, images: bool) -> Vec<ContentBlock> {
    let ctx = &attachment.ctx;
    let as_text = || vec![ContentBlock::from(context::paste_text(ctx, false))];
    match ctx {
        Context::Lines {
            path,
            rel,
            first,
            last,
            text: Some(body),
        }
        | Context::Unsaved {
            path: Some(path),
            rel,
            first,
            last,
            text: body,
        } => {
            let Some(uri) = context::file_uri(path, Some((*first, *last))) else {
                return as_text();
            };
            if embedded {
                let resource = TextResourceContents::new(body, uri).mime_type("text/plain".to_owned());
                let resource = EmbeddedResourceResource::TextResourceContents(resource);
                return vec![ContentBlock::Resource(EmbeddedResource::new(resource))];
            }
            vec![
                ContentBlock::ResourceLink(ResourceLink::new(rel, uri)),
                ContentBlock::from(context::quoted_text(ctx)),
            ]
        }
        // Oversized selections from saved files travel as links.
        Context::Lines {
            path,
            rel,
            first,
            last,
            text: None,
        } => vec![link(path, rel, Some((*first, *last)))],
        Context::Files(files) => files
            .iter()
            .enumerate()
            .map(|(index, (path, rel))| match attachment.images.get(&index) {
                Some(image) if images => ContentBlock::Image((**image).clone()),
                _ => link(path, rel, None),
            })
            .collect(),
        Context::Item {
            path,
            rel,
            line,
            message,
        } => vec![
            ContentBlock::from(format!("{rel}:{line}: {message}")),
            link(path, rel, None),
        ],
        Context::Unsaved { path: None, .. } | Context::Text { .. } | Context::Diagnostics { .. } => as_text(),
    }
}

fn link(path: &Path, rel: &str, lines: Option<(u32, u32)>) -> ContentBlock {
    match context::file_uri(path, lines) {
        Some(uri) => ContentBlock::ResourceLink(ResourceLink::new(rel, uri)),
        None => ContentBlock::from(rel),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::{Value, json};

    use super::*;

    fn wire(ctx: &Context, embedded: bool) -> Vec<Value> {
        blocks(&ctx.clone().into(), embedded, false)
            .iter()
            .map(|block| serde_json::to_value(block).unwrap())
            .collect()
    }

    fn file(name: &str) -> (PathBuf, String) {
        let path = std::env::current_dir().unwrap().join(name);
        let uri = ned_platform::file_uri::from_path(&path).unwrap();
        (path, uri)
    }

    #[test]
    fn file_text_is_embedded_only_for_an_agent_that_takes_it() {
        let (path, uri) = file("my file.rs");
        let saved = Context::Lines {
            path: path.clone(),
            rel: "my file.rs".into(),
            first: 2,
            last: 3,
            text: Some("b\nc\n".into()),
        };
        assert_eq!(
            wire(&saved, true),
            [json!({"type": "resource", "resource": {
                "uri": format!("{uri}#L2-3"), "mimeType": "text/plain", "text": "b\nc\n"}})]
        );
        let link = json!({"type": "resource_link", "uri": format!("{uri}#L2-3"), "name": "my file.rs"});
        assert_eq!(
            wire(&saved, false),
            [
                link.clone(),
                json!({"type": "text", "text": "From my file.rs:2-3:\n```\nb\nc\n```\n"})
            ]
        );
        let unsaved = Context::Unsaved {
            path: Some(path),
            rel: "my file.rs".into(),
            first: 2,
            last: 3,
            text: "b\nc\n".into(),
        };
        assert_eq!(wire(&unsaved, true), wire(&saved, true));
        assert_eq!(
            wire(&unsaved, false),
            [
                link,
                json!({"type": "text", "text": "From my file.rs:2-3 (unsaved):\n```\nb\nc\n```\n"})
            ]
        );
    }

    #[test]
    fn one_unrepresentable_marked_name_stops_the_whole_paste() {
        use ned_app::headless::Harness;
        use ned_core::buffer::{BufferKind, BufferSpec};
        use ned_core::list::{Item, ItemKind, Target};
        use ned_text::Text;

        let raw = ned_platform::remote::names::host_path_of_bytes(b"a\xff");
        if raw.to_str().is_some() {
            return;
        }
        let mut h = Harness::new(Default::default()).expect("editor");
        let dir = h.path("");
        h.update(|cx| {
            let ed = cx.editor();
            let mode = ned_core::mode::named(ed, "dir").unwrap();
            let buffer = ed.create_buffer(
                BufferSpec::new("files", BufferKind::Special)
                    .in_dir(dir.clone())
                    .with_text(Text::from("* x\n* y\n")),
            );
            let b = ed.buffers.get_mut(buffer).unwrap();
            b.major = mode;
            let entry = |p| Item::new(ItemKind::Entry).with_target(Target::Dir(p));
            b.items.push(0..3, entry("a\u{fffd}".into()));
            b.items.push(4..7, entry(raw));
            ed.flush(buffer);
            let gather = |embed| context::gather_at(ed, buffer, None, None, Some(&dir), embed);
            assert!(matches!(gather(false), Err(CmdError::User(_))));
            let links = wire(&gather(true).unwrap(), true);
            assert!(links[0]["uri"].as_str().unwrap().ends_with("a%EF%BF%BD"));
            assert!(links[1]["uri"].as_str().unwrap().ends_with("a%FF"));
        });
    }

    #[test]
    fn files_and_long_lines_go_as_links_and_the_rest_as_text() {
        let (path, uri) = file("a.rs");
        let long = Context::Lines {
            path: path.clone(),
            rel: "a.rs".into(),
            first: 2,
            last: 9000,
            text: None,
        };
        let link = |uri: &str| json!({"type": "resource_link", "uri": uri, "name": "a.rs"});
        assert_eq!(wire(&long, true), [link(&format!("{uri}#L2-9000"))]);
        assert_eq!(
            wire(&Context::Files(vec![(path.clone(), "a.rs".into())]), true),
            [link(&uri)]
        );
        let item = Context::Item {
            path,
            rel: "a.rs".into(),
            line: 4,
            message: "error: boom".into(),
        };
        assert_eq!(
            wire(&item, true),
            [json!({"type": "text", "text": "a.rs:4: error: boom"}), link(&uri)]
        );
        let text = Context::Text {
            from: "terminal t".into(),
            text: "x".into(),
        };
        assert_eq!(wire(&text, true)[0]["type"], "text");
        let relative = Context::Files(vec![("src/x".into(), "src/x".into())]);
        assert_eq!(
            wire(&relative, true),
            [json!({"type": "text", "text": "src/x"})],
            "no URI without a root"
        );
    }
}
