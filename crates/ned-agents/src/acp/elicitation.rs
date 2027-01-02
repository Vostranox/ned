// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2027 Vostranox

//! Questions are RPCs, separate from permission grants and from the user's next prompt.
//! Keep the current field immediately above the draft even while the agent is streaming.

use std::fmt::Write as _;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, Pos, SessionId, ViewId};
use ned_core::command::args::{ArgSpec, ArgValue, Initial};
use ned_core::prompt::{self, Asker, choice};
use ned_core::runtime::inbox::CoreSender;
use ned_core::{CmdError, CmdResult, Cx, Editor, Invocation, TaskScope};
use ned_rpc::RpcError;
use ned_text::SelectionSet;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use super::form::{self, Field, Form};
use super::{buffer, draft, permission, session, status};
use crate::{hub, live};

const OTHER: &str = "None of the above";

pub(super) struct Pending {
    pub number: u64,
    pub form: Form,
    field: usize,
    answers: Map<String, Value>,
    reply: oneshot::Sender<Value>,
    token: CancelToken,
    pub text: String,
    pub rows: Vec<Range<Pos>>,
}

impl Pending {
    fn current(&self) -> &Field {
        &self.form.fields[self.field]
    }

    pub fn summary(&self) -> String {
        buffer::first_line(&self.current().title)
    }

    fn note(&self) -> Option<&Field> {
        self.form
            .fields
            .get(self.field + 1)
            .filter(|f| f.note_for.as_deref() == Some(&self.current().id))
    }

    fn render(&mut self, label: &str) {
        let has_note = self.note().is_some();
        let field = &self.form.fields[self.field];
        let out = &mut self.text;
        out.clear();
        self.rows.clear();
        let _ = writeln!(out, "{label} asks: {}", buffer::shown(&field.title));
        for detail in [Some(&self.form.message), field.description.as_ref()]
            .into_iter()
            .flatten()
        {
            if detail != &field.title && detail != "Codex needs your input to continue." {
                let _ = writeln!(out, "  {}", buffer::shown(detail));
            }
        }
        out.push_str("  ↑ ↓ to choose · RET or double-click to answer\n");
        if field.choices.is_empty() {
            let start = out.len();
            out.push_str("  Enter an answer…\n");
            self.rows.push(start..out.len());
        }
        for (i, choice) in field.choices.iter().enumerate() {
            let start = out.len();
            let _ = write!(out, "  {}. {}", i + 1, buffer::shown(&choice.label));
            if choice.value == OTHER && has_note {
                out.push_str(" — Write your own answer");
            } else if let Some(description) = &choice.description {
                let _ = write!(out, " — {}", buffer::shown(description));
            }
            out.push('\n');
            self.rows.push(start..out.len());
        }
    }
}

// The connection can drop the client future when the turn, session or RPC ends.
struct Withdrawal {
    core: CoreSender,
    id: SessionId,
    conn: u64,
    token: CancelToken,
}

impl Drop for Withdrawal {
    fn drop(&mut self) {
        let (id, conn, token) = (self.id, self.conn, self.token.clone());
        token.cancel();
        self.core.apply("agents.acp", move |cx| {
            let Some(link) = hub::acp_link(cx.editor(), id).filter(|l| l.conn == conn) else {
                return;
            };
            let Some(index) = link.forms.iter().position(|q| q.token.same(&token)) else {
                return;
            };
            link.forms.remove(index);
            if index == 0 {
                changed(cx, id);
            }
        });
    }
}

pub(super) async fn ask(
    core: CoreSender,
    id: SessionId,
    conn: u64,
    request: Value,
    token: CancelToken,
) -> Result<Value, RpcError> {
    let form = form::parse(&request).map_err(RpcError::invalid_params)?;
    let (reply, receive) = oneshot::channel();
    let _withdraw = Withdrawal {
        core: core.clone(),
        id,
        conn,
        token: token.clone(),
    };
    core.apply("agents.acp", move |cx| {
        let ed = cx.editor();
        if token.is_cancelled() || hub::was_killed(ed, id) {
            return;
        }
        let Some(s) = hub::session_ref(ed, id) else { return };
        let previous = (s.state, s.reason.as_deref().map(str::to_owned));
        let Some(link) = hub::acp_link(ed, id).filter(|l| l.conn == conn) else {
            return;
        };
        if link.phase != session::Phase::Ready
            || link.turn.as_ref().is_some_and(|t| t.cancelled)
            || link.forms.len() >= 8
        {
            return;
        }
        if link.turn.is_none() && link.forms.is_empty() {
            link.after_forms = Some(previous);
        }
        let mut q = Pending {
            number: link.number(),
            form,
            field: 0,
            answers: Map::new(),
            reply,
            token,
            text: String::new(),
            rows: Vec::new(),
        };
        q.render(&link.adapter.label);
        link.forms.push_back(q);
        if link.forms.len() == 1 {
            changed(cx, id);
        }
    });
    Ok(receive.await.unwrap_or_else(|_| json!({"action": "cancel"})))
}

fn changed(cx: &mut Cx<'_>, id: SessionId) {
    let now = cx.services().clock.now();
    if let Some(link) = hub::acp_link(cx.editor(), id) {
        link.question_changed = Some(now);
    }
    session::report_turn(cx, id);
    status::refresh(cx, id);
}

pub(super) fn cancel(cx: &mut Cx<'_>, id: SessionId) {
    if let Some(link) = hub::acp_link(cx.editor(), id) {
        link.forms.clear();
        changed(cx, id);
    }
}

pub(super) fn open(ed: &Editor, id: SessionId) -> Option<&Pending> {
    let link = hub::acp_ref(ed, id)?;
    let q = link.forms.front()?;
    (link.reviews.is_empty() && permission::open(ed, id).is_none() && !hub::was_killed(ed, id)).then_some(q)
}

pub(crate) fn waiting(ed: &Editor, id: SessionId) -> bool {
    open(ed, id).is_some()
}

pub(super) fn last_option(ed: &Editor, b: BufferId) -> Option<Pos> {
    let q = open(ed, hub::session_in(ed, b)?)?;
    Some(origin(ed, b, q)? + q.rows.last()?.start)
}

// The final newline of the form is the read-only separator before the draft.
fn origin(ed: &Editor, b: BufferId, q: &Pending) -> Option<Pos> {
    let (end, start) = buffer::boundaries(ed, b)?;
    start.checked_sub(q.text.len()).filter(|&at| at > end)
}

fn at(ed: &Editor, b: BufferId, q: &Pending, pos: Pos) -> Option<usize> {
    let offset = pos.checked_sub(origin(ed, b, q)?)?;
    q.rows.iter().position(|r| r.contains(&offset))
}

pub(super) fn at_point(ed: &Editor, view: ViewId) -> Option<usize> {
    let view = ed.views.get(view)?;
    let q = open(ed, hub::session_in(ed, view.buffer)?)?;
    at(ed, view.buffer, q, view.sels.primary().head)
}

pub(crate) fn answer(cx: &mut Cx<'_>, inv: &Invocation, id: SessionId) -> CmdResult {
    let ed = cx.editor();
    let b = session::buffer_of(ed, id).ok_or_else(hub::gone)?;
    if b != inv.buffer {
        return live::visit(cx, inv.frame, b);
    }
    ed.flush(b);
    let q = open(ed, id).ok_or_else(|| permission::no_longer(ed, id))?;
    let head = ed.views[inv.view].sels.primary().head;
    if let Some(index) = at(ed, b, q, head) {
        return choose(cx, id, index);
    }
    let start = origin(ed, b, q).ok_or(CmdError::Cancelled)?;
    ed.views[inv.view].sels = SelectionSet::new(start + q.rows[0].start);
    Ok(())
}

pub(super) fn click(cx: &mut Cx<'_>, view: ViewId, pos: Pos, clicks: u8) {
    if clicks != 2 {
        return;
    }
    let ed = cx.editor();
    let b = ed.views[view].buffer;
    ed.flush(b);
    if let Some(id) = hub::session_in(ed, b)
        && let Some(q) = open(ed, id)
        && let Some(index) = at(ed, b, q, pos)
    {
        let _ = choose(cx, id, index);
    }
}

fn choose(cx: &mut Cx<'_>, id: SessionId, index: usize) -> CmdResult {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let link = hub::acp_ref(ed, id).ok_or_else(hub::gone)?;
    let q = open(ed, id).ok_or_else(|| permission::no_longer(ed, id))?;
    if q.token.is_cancelled()
        || link
            .question_changed
            .is_some_and(|at| now.saturating_duration_since(at) < choice::REST)
    {
        return Err(CmdError::UserLiteral(
            format!("New question: {}", q.summary()).into(),
        ));
    }
    let key = (link.conn, q.number);
    let field = q.current();
    let selected = field.choices.get(index);
    let text_field = match selected {
        None => Some(field),
        Some(c) if c.value == OTHER => q.note(),
        _ => None,
    };
    let Some(text_field) = text_field else {
        return submit(cx, id, key, index, None);
    };
    let asker = Asker::focused(ed, q.token.child()).ok_or(CmdError::Cancelled)?;
    let spec = ArgSpec::Text {
        prompt: format!("{}: ", buffer::first_line(&text_field.title)).into(),
        history: None,
        initial: Initial::Empty,
    };
    cx.spawn(TaskScope::Detached, "agents.acp", move |core| {
        Box::pin(async move {
            if let Ok(ArgValue::Text(text)) = prompt::ask(&core, asker, &spec, None).await {
                let _ = core.update(|cx| submit(cx, id, key, index, Some(text)));
            }
        })
    });
    Ok(())
}

fn submit(
    cx: &mut Cx<'_>,
    id: SessionId,
    (conn, number): (u64, u64),
    index: usize,
    text: Option<Arc<str>>,
) -> CmdResult {
    let ed = cx.editor();
    let b = session::buffer_of(ed, id).ok_or_else(hub::gone)?;
    let q = open(ed, id)
        .filter(|q| q.number == number && !q.token.is_cancelled())
        .ok_or(CmdError::Cancelled)?;
    if text.as_ref().is_some_and(|s| s.trim().is_empty())
        && (q.current().required || q.form.asynchronous || q.note().is_some())
    {
        ed.message("Enter an answer first");
        return Ok(());
    }
    let link = hub::acp_link(ed, id)
        .filter(|l| l.conn == conn)
        .ok_or(CmdError::Cancelled)?;
    let mut q = link.forms.pop_front().ok_or(CmdError::Cancelled)?;
    let note = q.note().map(|f| f.id.clone());
    let field = &q.form.fields[q.field];
    let mut label = String::new();
    if let Some(c) = field.choices.get(index) {
        q.answers.insert(field.id.clone(), c.value.clone());
        label.clone_from(&c.label);
    }
    if let Some(text) = text.filter(|s| !s.trim().is_empty()) {
        q.answers.insert(
            note.as_ref().unwrap_or(&field.id).clone(),
            Value::String(text.to_string()),
        );
        label = text.to_string();
    }
    let summary = format!("{} — {}", q.summary(), buffer::first_line(&label));
    q.field += if note.is_some() { 2 } else { 1 };
    if q.field == q.form.fields.len() {
        let _ = q.reply.send(json!({"action": "accept", "content": q.answers}));
    } else {
        q.number = link.number();
        q.render(&link.adapter.label);
        link.forms.push_front(q);
    }
    session::note(cx, id, &summary);
    changed(cx, id);
    super::prompt::go_to(cx, b)?;
    draft::mark_returned(cx, b);
    Ok(())
}
