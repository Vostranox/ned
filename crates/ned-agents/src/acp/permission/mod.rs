// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The first pending question owns the option rows. Its number changes even
//! when the agent revises a request without changing its id.

pub(super) mod visibility;

use std::fmt::Write as _;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use agent_client_protocol_schema::v1::{
    PermissionOptionId, PermissionOptionKind, SessionConfigKind, SessionConfigOptionCategory,
    SessionConfigSelectOptions, ToolCallContent, ToolCallLocation, ToolKind,
};
use ned_acp::client::{PermissionAsk, PermissionKey, Withdrawn};
use ned_acp::conn::Ready;
use ned_acp::decode::{Item, PermissionChoice};
use ned_acp::thread::{Delta, Entry, EntryId};
use ned_base::{BufferId, CancelToken, FaceId, Pos, Prio, SessionId, ViewId};
use ned_core::command::def::CmdResult;
use ned_core::command::invocation::Invocation;
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::files::visit::abbreviate;
use ned_core::keymap::describe::KeyNames;
use ned_core::prompt::choice;
use ned_core::redisplay::view::KeepLineVisible;
use ned_core::{CmdError, Cx, Editor, TaskScope};
use ned_git::parse::diff::LineKind;
use ned_git_ui::diff_look::{DiffStyle, LookFaces};
use ned_text::{Anchor, Gravity, SelectionSet, SpanKeys, SpanPatch, SpanProps, Sticky, Text};
use rustc_hash::FxHashMap;
use smallvec::{SmallVec, smallvec};

use self::visibility::Part;
use super::{buffer, draft, render, session, status, visit};
use crate::notify::{self, Decision};
use crate::review::udiff;
use crate::{hub, list_buffer, live};

const OPTIONS: &str = "on-agent-permission";

/// The end of each open tool's entry, including any answers already given there.
pub(super) type Calls = FxHashMap<EntryId, Anchor>;

struct Block {
    start: Anchor,
    end: Anchor,
    heading: usize,
    preview: Vec<visit::Edit>,
}

/// The edit still awaits permission, so look for the old text in the file.
pub(super) fn file_at(ed: &Editor, b: BufferId, point: Pos) -> Option<visit::File> {
    let question = open(ed, hub::session_in(ed, b)?)?;
    let block = question.block.as_ref()?;
    let range = block.range(ed, b)?;
    let start = range.start + block.heading;
    if !(start..range.end).contains(&point) {
        return None;
    }
    let text = ed.buffers.get(b)?.text();
    let row = text.line_of(point) - text.line_of(start);
    visit::edit_at(&block.preview, row)
}

impl Block {
    fn range(&self, ed: &Editor, b: BufferId) -> Option<Range<Pos>> {
        let tree = ed.buffers.get(b)?.anchors();
        let start = tree.pos(self.start.id())?;
        let end = tree.pos(self.end.id())?;
        (start < end).then_some(start..end)
    }
}

pub(crate) struct Question {
    /// The agent may reuse a request id, so ned assigns its own number.
    pub(crate) number: u64,
    pub(crate) ask: PermissionAsk,
    cwd: Option<String>,
    revised_input: bool,
    labels: Vec<Arc<str>>,
    block: Option<Block>,
    /// Stop preparing the preview when its question goes away.
    over: CancelToken,
}

impl Question {
    fn title(&self) -> String {
        let call = &self.ask.call;
        let mut title = render::tool_title(call).into_owned();
        if self.revised_input
            && let Some(input) = &call.raw_input
            && !input
                .as_object()
                .is_some_and(|map| map.len() == 1 && input["command"].is_string())
        {
            let _ = write!(title, "  {}", buffer::shown(&input.to_string()));
        }
        title
    }

    pub(super) fn summary(&self) -> String {
        let title = buffer::first_line(&self.title());
        match &self.cwd {
            Some(cwd) => format!("in {cwd}: {title}"),
            None => title,
        }
    }

    fn direct(&self, modes: &[Arc<str>], decision: Decision) -> Option<usize> {
        direct(&self.ask.request.options, self.ask.call.kind, modes, decision)
    }

    pub(crate) fn first(&self, decision: Decision) -> Option<usize> {
        let kind = kind_of(decision);
        self.ask.request.options.iter().position(|o| o.kind == Some(kind))
    }

    fn option_row(&self, ed: &Editor, b: BufferId, index: usize) -> Option<Range<Pos>> {
        // Each label takes one line at the end, however large the preview above it.
        let block = self.block.as_ref()?.range(ed, b)?;
        let buf = ed.buffers.get(b)?;
        let from_end = u32::try_from(self.labels.len().checked_sub(index)?).ok()?;
        let line = buf.text().line_of(block.end).checked_sub(from_end)?;
        let range = buf.text().line_range(line);
        if !block.contains(&range.start) {
            return None;
        }
        let props = buf.spans().at(range.start)?;
        let row = props.data.as_ref()?.downcast_ref::<Row>()?;
        (row.number == self.number && row.index == index).then_some(range)
    }

    pub(super) fn last_option(&self, ed: &Editor, b: BufferId) -> Option<Pos> {
        Some(self.option_row(ed, b, self.labels.len().checked_sub(1)?)?.start)
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        self.over.cancel();
    }
}

/// Only a question already displayed in the thread can be answered.
pub(crate) fn open(ed: &Editor, id: SessionId) -> Option<&Question> {
    let question = hub::acp_ref(ed, id)?.asked.front()?;
    question.block.as_ref()?.range(ed, session::buffer_of(ed, id)?)?;
    Some(question)
}

pub(crate) fn identity(ed: &Editor, id: SessionId) -> Option<(u64, u64)> {
    Some((hub::acp_ref(ed, id)?.conn, open(ed, id)?.number))
}

/// A question and its tool can reach the core in either order.
pub(super) fn tool(cx: &mut Cx<'_>, id: SessionId, change: &Delta) {
    let (entry, state) = match change {
        Delta::Added(entry, Entry::ToolCall(call)) => (*entry, Some(call.status)),
        Delta::CallChanged(entry, patch) => (*entry, patch.status),
        _ => return,
    };
    let ed = cx.editor();
    let Some(b) = session::buffer_of(ed, id) else {
        return;
    };
    let Some(turn) = hub::acp_link(ed, id).and_then(|link| link.turn.as_mut()) else {
        return;
    };
    if state.is_some_and(|state| !state.is_open()) {
        turn.calls.remove(&entry);
        return;
    }
    if turn.calls.contains_key(&entry) {
        return;
    }
    let Some(end) = render::call_end(ed, b, entry) else {
        return;
    };
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let at = buffer.derived().anchors.hold(end, Gravity::Left);
    if let Some(link) = hub::acp_link(ed, id)
        && let Some(turn) = &mut link.turn
    {
        turn.calls.insert(entry, at);
        if link
            .asked
            .front()
            .is_some_and(|q| q.ask.entry == entry && q.block.is_none())
        {
            show(cx, id);
        }
    }
}

fn other_directory(ed: &Editor, id: SessionId, ask: &PermissionAsk) -> Option<String> {
    let dir = Path::new(ask.call.raw_input.as_ref()?.get("cwd")?.as_str()?);
    let thread = buffer::thread(ed, session::buffer_of(ed, id)?)?;
    (dir != thread.cwd.as_path()).then(|| buffer::shown(&abbreviate(dir)))
}

pub(crate) fn register(cx: &mut Cx<'_>, id: SessionId, conn: u64, ask: PermissionAsk) {
    if hub::was_killed(cx.editor(), id) {
        return;
    }
    let ed = cx.editor();
    let cwd = other_directory(ed, id, &ask);
    let Some(link) = hub::acp_link(ed, id).filter(|link| link.conn == conn) else {
        return;
    };
    if link.phase == session::Phase::Ended || link.turn.as_ref().is_some_and(|turn| turn.cancelled) {
        return;
    }
    let position = link.asked.iter().position(|q| ask.key.replaces(&q.ask.key));
    let revised_input = position.is_some_and(|i| {
        let old = &link.asked[i];
        old.revised_input || old.ask.call.raw_input != ask.call.raw_input
    });
    let at = position.unwrap_or(link.asked.len());
    if position == Some(0) {
        finish(cx, id, None);
    } else if position.is_some() {
        link.asked.remove(at);
    }
    let Some(link) = hub::acp_link(cx.editor(), id) else {
        return;
    };
    let number = link.number();
    link.asked.insert(
        at,
        Question {
            number,
            labels: labels(&ask.request.options),
            ask,
            cwd,
            revised_input,
            block: None,
            over: CancelToken::detached(),
        },
    );
    if at == 0 {
        show(cx, id);
    }
}

pub(crate) fn withdraw(cx: &mut Cx<'_>, id: SessionId, conn: u64, key: &PermissionKey, why: Withdrawn) {
    let Some(link) = hub::acp_link(cx.editor(), id).filter(|link| link.conn == conn) else {
        return;
    };
    if link.asked.front().is_none_or(|q| &q.ask.key != key) {
        link.asked.retain(|q| &q.ask.key != key);
        return;
    }
    if matches!(why, Withdrawn::ByAgent | Withdrawn::ToolEnded) {
        finish(cx, id, None);
        show(cx, id);
    } else {
        // Withdrawing all questions must not briefly announce the next one.
        clear(cx, id);
        if why == Withdrawn::TurnCancelled {
            session::report_turn(cx, id);
            status::refresh(cx, id);
        }
    }
}

/// Remove the rows even if the engine's withdrawals are still in transit.
pub(super) fn clear(cx: &mut Cx<'_>, id: SessionId) {
    finish(cx, id, None);
    if let Some(link) = hub::acp_link(cx.editor(), id) {
        link.asked.clear();
    }
}

fn finish(cx: &mut Cx<'_>, id: SessionId, choice: Option<(&str, &PermissionOptionId)>) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(link) = hub::acp_link(ed, id) else { return };
    let Some(question) = link.asked.pop_front() else {
        return;
    };
    link.question_changed = Some(now);
    let Some(b) = session::buffer_of(ed, id) else {
        return;
    };
    ed.flush(b);
    if let Some(buf) = ed.buffers.get_mut(b) {
        buf.ext.remove::<KeepLineVisible>();
    }
    let entry = question.ask.entry;
    render::set_question(cx, b, None);
    let text = if let Some((name, option)) = choice {
        render::answered(cx, id, &question.ask, option);
        format!("You chose: {name}\n")
    } else {
        String::new()
    };
    let ed = cx.editor();
    let Some(range) = question.block.as_ref().and_then(|block| block.range(ed, b)) else {
        if !text.is_empty() {
            buffer::note(cx, b, &text);
        }
        return;
    };
    let end = range.start + text.len();
    if !buffer::write(cx, b, range, &text, buffer::Style::Plain) || text.is_empty() {
        return;
    }
    // A tool can ask again. Its next question follows this answer.
    let ed = cx.editor();
    if let Some(at) = hub::acp_ref(ed, id)
        .and_then(|link| link.turn.as_ref()?.calls.get(&entry))
        .map(Anchor::id)
        && let Some(buf) = ed.buffers.get_mut(b)
    {
        buf.derived().anchors.set(at, end);
    }
}

fn modes(ready: Option<&Ready>) -> Vec<Arc<str>> {
    let Some(ready) = ready else {
        return Vec::new();
    };
    let listed = ready.modes.iter().flat_map(|modes| &modes.available_modes);
    let mut ids: Vec<Arc<str>> = listed.map(|mode| Arc::from(&*mode.id.0)).collect();
    for option in ready.config_options.iter().flatten() {
        let SessionConfigKind::Select(select) = &option.kind else {
            continue;
        };
        if super::options::category(option) != Some(SessionConfigOptionCategory::Mode) {
            continue;
        }
        match &select.options {
            SessionConfigSelectOptions::Ungrouped(values) => {
                ids.extend(values.iter().map(|value| Arc::from(&*value.value.0)));
            }
            SessionConfigSelectOptions::Grouped(groups) => {
                let values = groups.iter().flat_map(|group| &group.options);
                ids.extend(values.map(|value| Arc::from(&*value.value.0)));
            }
            _ => {}
        }
    }
    ids
}

/// A shortcut needs a single matching option. Mode changes require an explicit choice,
/// even when only the option id indicates the new mode.
fn direct(
    options: &[PermissionChoice],
    call: ToolKind,
    modes: &[Arc<str>],
    decision: Decision,
) -> Option<usize> {
    let kind = kind_of(decision);
    let mut of_kind = options
        .iter()
        .enumerate()
        .filter(|(_, option)| option.kind == Some(kind));
    let (index, only) = of_kind.next().filter(|_| of_kind.next().is_none())?;
    let changes_mode = decision != Decision::Deny
        && (call == ToolKind::SwitchMode || modes.iter().any(|mode| **mode == *only.id.0));
    (!changes_mode).then_some(index)
}

fn kind_of(decision: Decision) -> PermissionOptionKind {
    match decision {
        Decision::Allow => PermissionOptionKind::AllowOnce,
        Decision::AllowSession => PermissionOptionKind::AllowAlways,
        Decision::Deny => PermissionOptionKind::RejectOnce,
    }
}

fn labels(options: &[PermissionChoice]) -> Vec<Arc<str>> {
    super::choice_labels(options.iter().map(|option| {
        (
            option.name.as_str(),
            option.kind_name.as_str(),
            option.id.0.as_ref(),
        )
    }))
}

struct Row {
    number: u64,
    index: usize,
}

fn at_point(ed: &Editor, view: ViewId) -> Option<usize> {
    let view = ed.views.get(view)?;
    let question = open(ed, hub::session_in(ed, view.buffer)?)?;
    let point = view.sels.primary().head;
    // Yanking a row also copies its data, even from another conversation.
    if !question.block.as_ref()?.range(ed, view.buffer)?.contains(&point) {
        return None;
    }
    let props = ed.buffers.get(view.buffer)?.spans().at(point)?;
    let row = props.data.as_ref()?.downcast_ref::<Row>()?;
    (row.number == question.number).then_some(row.index)
}

fn settled(ed: &Editor, inv: &Invocation, id: SessionId, banner: bool, now: Instant) -> bool {
    let ready = |id| {
        hub::acp_ref(ed, id)
            .and_then(|link| link.question_changed)
            .is_none_or(|at| now.saturating_duration_since(at) >= choice::REST)
    };
    if !banner {
        return ready(id);
    }
    // A second banner may have disappeared between the prefix and the answer key.
    ed.frames
        .get(inv.frame)
        .and_then(|frame| frame.tab())
        .is_some_and(|tab| {
            tab.windows()
                .into_iter()
                .filter_map(|v| hub::session_in(ed, ed.views.get(v)?.buffer))
                .all(ready)
        })
}

fn new_question(question: &Question) -> CmdError {
    CmdError::UserLiteral(format!("New question: {}", question.summary()).into())
}

pub(crate) fn answer(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    id: SessionId,
    decision: Option<Decision>,
) -> CmdResult {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let b = session::buffer_of(ed, id).ok_or_else(hub::gone)?;
    ed.flush(b);
    let outside = b != inv.buffer;
    let banner = outside && notify::addressed(ed, inv.view, inv.buffer)?.is_none();
    let question = open(ed, id).ok_or_else(|| no_longer(ed, id))?;
    let number = question.number;
    if !settled(ed, inv, id, banner, now) {
        return Err(new_question(question));
    }
    let index = if let Some(decision) = decision {
        let link = hub::acp_ref(ed, id).ok_or_else(hub::gone)?;
        let Some(index) = question.direct(&modes(link.ready.as_ref()), decision) else {
            let index = question.first(decision).ok_or_else(|| {
                let action = match decision {
                    Decision::Allow => "allow once",
                    Decision::AllowSession => "always allow",
                    Decision::Deny => "deny once",
                };
                CmdError::user(format!("The agent offers no option to {action}"))
            })?;
            return go_to_question(cx, inv, id, b, Some(index));
        };
        index
    } else if !outside && let Some(index) = at_point(ed, inv.view) {
        index
    } else {
        return go_to_question(cx, inv, id, b, Some(0));
    };
    question
        .option_row(ed, b, index)
        .ok_or_else(|| no_longer(ed, id))?;
    let always = decision == Some(Decision::AllowSession);
    let ready = |view, part| visibility::ready(ed, id, view, part, now);
    let read = if !outside {
        ready(inv.view, Part::Option(index))
    } else if question.title().contains('\n') {
        None
    } else if banner {
        notify::full_banner(ed, inv, id).and_then(|view| {
            let task = ready(view, Part::Banner)?;
            let scope = !always || ready(view, Part::Option(index))?;
            Some(task && scope)
        })
    } else {
        // Live has only a short description. The agents list can show the whole
        // command, but never the scope of a standing grant.
        if always || list_buffer::task_range(ed, inv.view, id, &question.summary()).is_none() {
            None
        } else {
            ready(inv.view, Part::Task)
        }
    };
    match read {
        None => return go_to_question(cx, inv, id, b, Some(index)),
        Some(false) => return Err(new_question(question)),
        Some(true) => {}
    }
    send(cx, id, number, index)?;
    if decision.is_none() {
        super::prompt::go_to(cx, b)?;
        draft::mark_returned(cx, b);
    }
    Ok(())
}

/// Without a matching option, land on the heading so Enter cannot give a different answer.
pub(crate) fn go_to_question(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    id: SessionId,
    b: BufferId,
    index: Option<usize>,
) -> CmdResult {
    let ed = cx.editor();
    ed.flush(b);
    let key = identity(ed, id).ok_or_else(|| no_longer(ed, id))?;
    let views: SmallVec<[ViewId; 2]> = if inv.buffer == b {
        smallvec![inv.view]
    } else {
        live::visit_draft(cx, live::VisitFrom::Window(inv.view), b)?.collect()
    };
    let now = cx.services().clock.now();
    let ed = cx.editor();
    ed.flush(b);
    if identity(ed, id) != Some(key) {
        return Err(no_longer(ed, id));
    }
    let row = open(ed, id)
        .and_then(|q| match index {
            Some(index) => q.option_row(ed, b, index),
            None => q.block.as_ref()?.range(ed, b),
        })
        .ok_or_else(|| no_longer(ed, id))?;
    for view in views {
        let window = ed
            .views
            .get_mut(view)
            .filter(|v| v.buffer == b)
            .ok_or_else(hub::gone)?;
        window.sels = SelectionSet::new(row.start);
        window.layout.set_hscroll(0);
    }
    hub::acp_link(ed, id).ok_or_else(hub::gone)?.question_changed = Some(now);
    Ok(())
}

/// Keep the user's place in a draft when the question is right above it.
pub(crate) fn reveal(cx: &mut Cx<'_>, view: ViewId, id: SessionId) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let b = ed.views[view].buffer;
    ed.flush(b);
    let Some((end, prompt)) = buffer::parts(ed, b) else {
        return;
    };
    let Some(range) = open(ed, id).and_then(|q| q.block.as_ref()?.range(ed, b)) else {
        return;
    };
    if range.end != end || ed.views[view].sels.primary().head < prompt {
        ed.views[view].sels = SelectionSet::new(range.start);
    }
    if let Some(link) = hub::acp_link(ed, id) {
        link.question_changed = Some(now);
    }
}

fn send(cx: &mut Cx<'_>, id: SessionId, number: u64, index: usize) -> CmdResult {
    let ed = cx.editor();
    let link = hub::acp_ref(ed, id).ok_or_else(hub::gone)?;
    let question = open(ed, id)
        .filter(|q| q.number == number)
        .ok_or_else(|| no_longer(ed, id))?;
    let choice = question
        .ask
        .request
        .options
        .get(index)
        .ok_or_else(|| no_longer(ed, id))?;
    let name = Arc::clone(&question.labels[index]);
    let option = choice.id.clone();
    let sent = link.handle.answer(&question.ask.key, &option).is_ok();
    if !sent {
        return Err(no_longer(cx.editor(), id));
    }
    finish(cx, id, Some((&name, &option)));
    show(cx, id);
    let ed = cx.editor();
    let label = hub::name_of(ed, id).unwrap_or_default();
    ed.message_literal(format!("→ {label}: {name}"));
    Ok(())
}

pub(crate) fn no_longer(ed: &Editor, id: SessionId) -> CmdError {
    let name = hub::name_of(ed, id).unwrap_or_default();
    CmdError::user(format!("{name} no longer asks this"))
}

const ANSWERS: [(&str, Decision); 3] = [
    ("agents.allow", Decision::Allow),
    ("agents.allow_always", Decision::AllowSession),
    ("agents.deny", Decision::Deny),
];

pub(crate) fn banner_hint(keys: &mut KeyNames<'_>, question: &Question) -> String {
    let mut hints = Vec::new();
    let mut unbound = Vec::new();
    for (command, decision) in ANSWERS {
        if question.first(decision).is_none() {
            continue;
        }
        let action = match decision {
            Decision::Allow => "allow",
            Decision::AllowSession => "allow always",
            Decision::Deny => "deny",
        };
        if let Some(key) = keys.bound_key(command) {
            hints.push(format!("{key} {action}"));
        } else {
            unbound.push((command, action));
        }
    }
    // Never mix list-only keys with keys that work in the selected window.
    if hints.is_empty() && !unbound.is_empty() {
        for (command, action) in unbound {
            hints.push(format!("{} {action}", keys.key_in("agent-list", command)));
        }
        return format!("{} in agents", hints.join("   "));
    }
    hints.join("   ")
}

fn show(cx: &mut Cx<'_>, id: SessionId) {
    insert_question(cx, id);
    session::report_turn(cx, id);
    status::refresh(cx, id);
}

fn insert_question(cx: &mut Cx<'_>, id: SessionId) {
    let ed = cx.editor();
    let Some(b) = session::buffer_of(ed, id) else {
        return;
    };
    ed.flush(b);
    let Some(link) = hub::acp_ref(ed, id) else { return };
    if let Some(question) = link.asked.front() {
        let Some(call) = link
            .turn
            .as_ref()
            .and_then(|turn| turn.calls.get(&question.ask.entry))
        else {
            return;
        };
        let Some(at) = ed.buffers.get(b).and_then(|buf| buf.anchors().pos(call.id())) else {
            return;
        };
        let mut lines = Lines::default();
        let title = question.title();
        let mut command = title.lines();
        let first = buffer::multiline(command.next().unwrap_or_default());
        lines.styled(
            &format!("{} asks: {first}", link.adapter.label),
            notify::faces(ed).map(|faces| faces.blocked_mark),
        );
        for line in command {
            let _ = writeln!(lines.text, "    {}", buffer::multiline(line));
        }
        if let Some(cwd) = &question.cwd {
            let _ = writeln!(lines.text, "in {cwd}");
        }
        let heading = lines.text.len();
        options(ed, b, link, question, &mut lines);
        let end = at + lines.text.len();
        if !lines.insert(cx, b, at) {
            return;
        }
        let shown = cx.services().clock.now();
        let ed = cx.editor();
        let Some(buf) = ed.buffers.get_mut(b) else { return };
        buf.ext
            .insert(KeepLineVisible(|ed, view| at_point(ed, view).is_some()));
        let anchors = buf.derived().anchors;
        let block = Block {
            start: anchors.hold(at, Gravity::Right),
            end: anchors.hold(end, Gravity::Left),
            heading,
            preview: Vec::new(),
        };
        if let Some(link) = hub::acp_link(ed, id)
            && let Some(q) = link.asked.front_mut()
        {
            link.question_changed = Some(shown);
            q.block = Some(block);
            let content = std::mem::take(&mut q.ask.call.content);
            let locations = std::mem::take(&mut q.ask.call.locations);
            let over = q.over.clone();
            let diff = content
                .iter()
                .any(|item| matches!(item, Item::Known(ToolCallContent::Diff(_))));
            let entry = q.ask.entry;
            render::set_question(cx, b, Some((entry, diff)));
            if diff {
                preview(cx, id, b, content, locations, over);
            }
        }
    }
}

/// Put a key next to a row only when it would choose that option directly.
fn options(ed: &Editor, b: BufferId, link: &session::Link, question: &Question, lines: &mut Lines) {
    let modes = modes(link.ready.as_ref());
    let mut names = KeyNames::new(ed, b);
    let keys: Vec<(String, usize)> = ANSWERS
        .iter()
        .filter_map(|(command, decision)| {
            let index = question.direct(&modes, *decision)?;
            Some((names.bound_key(command)?, index))
        })
        .collect();
    let width = keys.iter().map(|(key, _)| key.chars().count()).max().unwrap_or(0);
    let out = &mut lines.text;
    for (index, label) in question.labels.iter().enumerate() {
        let key = keys.iter().find(|(_, i)| *i == index);
        let start = out.len();
        if let Some((key, _)) = key {
            let _ = write!(out, "  {key:width$}  ");
        } else {
            out.push_str("  ");
        }
        let _ = writeln!(out, "{label}");
        let props = SpanProps {
            keymap: ed.reg.keymaps.id(OPTIONS),
            data: Some(Arc::new(Row {
                number: question.number,
                index,
            })),
            ..SpanProps::default()
        };
        lines.spans.push((
            start..out.len(),
            SpanPatch {
                keys: SpanKeys::KEYMAP | SpanKeys::DATA,
                props,
            },
        ));
    }
}

#[derive(Default)]
pub(super) struct Lines {
    pub(super) text: String,
    pub(super) spans: Vec<(Range<Pos>, SpanPatch)>,
    pub(super) added: usize,
    pub(super) removed: usize,
    pub(super) preview: Vec<visit::Edit>,
}

impl Lines {
    fn line(&mut self, text: &str, face: Option<FaceId>) {
        self.styled(&buffer::first_line(text), face);
    }

    fn styled(&mut self, text: &str, face: Option<FaceId>) {
        let start = self.text.len();
        let _ = writeln!(self.text, "{text}");
        if face.is_none() {
            return;
        }
        if let Some((range, patch)) = self.spans.last_mut()
            && range.end == start
            && patch.props.face == face
        {
            range.end = self.text.len();
            return;
        }
        let props = SpanProps {
            face,
            ..SpanProps::default()
        };
        self.spans.push((
            start..self.text.len(),
            SpanPatch {
                keys: SpanKeys::FACE,
                props,
            },
        ));
    }

    fn insert(self, cx: &mut Cx<'_>, b: BufferId, at: Pos) -> bool {
        if !buffer::write(cx, b, at..at, &self.text, buffer::Style::Plain) {
            return false;
        }
        if let Ok(mut tx) = cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO) {
            for (range, mut patch) in self.spans {
                patch.props.sticky = Sticky {
                    rear_nonsticky: patch.keys,
                    ..Sticky::default()
                };
                let _ = tx.set_span(at + range.start..at + range.end, patch);
            }
        }
        commit_buffer(cx, b);
        true
    }
}

/// Compare only the two sides the agent sent. They may be snippets, even several for one file.
fn preview(
    cx: &mut Cx<'_>,
    id: SessionId,
    b: BufferId,
    content: Vec<Item<ToolCallContent>>,
    locations: Vec<ToolCallLocation>,
    over: CancelToken,
) {
    let diff = prepare_diff(cx, b, content, locations, over.clone(), true);
    cx.spawn(TaskScope::Detached, "agents.acp", move |core| {
        Box::pin(async move {
            let Ok(mut lines) = diff.await else { return };
            let _ = core.update(|cx| {
                let ed = cx.editor();
                ed.flush(b);
                let q = open(ed, id).filter(|q| q.over.same(&over))?;
                let block = q.block.as_ref()?;
                let at = block.range(ed, b)?.start + block.heading;
                let preview = std::mem::take(&mut lines.preview);
                if lines.insert(cx, b, at)
                    && let Some(block) =
                        hub::acp_link(cx.editor(), id).and_then(|link| link.asked.front_mut()?.block.as_mut())
                {
                    block.preview = preview;
                }
                Some(())
            });
        })
    });
}

pub(super) fn prepare_diff(
    cx: &mut Cx<'_>,
    b: BufferId,
    content: Vec<Item<ToolCallContent>>,
    locations: Vec<ToolCallLocation>,
    cancel: CancelToken,
    pending: bool,
) -> impl Future<Output = Result<Lines, ned_base::Cancelled>> + use<> {
    let ed = cx.editor();
    let dir = ed.buffers.get(b).map(|buf| buf.dir.clone()).unwrap_or_default();
    let style = DiffStyle::of(ed).ok();
    let faces = ed.ext.get::<LookFaces>().copied();
    cx.services().cpu.run(Prio::Interactive, cancel, move |token| {
        diff_lines(content, &locations, &dir, pending, style.as_ref(), faces, token)
    })
}

fn diff_lines(
    content: Vec<Item<ToolCallContent>>,
    locations: &[ToolCallLocation],
    dir: &Path,
    pending: bool,
    style: Option<&DiffStyle>,
    faces: Option<LookFaces>,
    cancel: &CancelToken,
) -> Lines {
    let mut lines = Lines::default();
    let show_path = pending || content.len() > 1;
    let starts = visit::edit_lines(&content, locations);
    for (item, line) in content.into_iter().zip(starts) {
        let Item::Known(ToolCallContent::Diff(diff)) = item else {
            continue;
        };
        if cancel.is_cancelled() {
            break;
        }
        let path = diff.path.to_string_lossy();
        let old = Text::from(diff.old_text.as_deref().unwrap_or_default());
        let new = Text::from(diff.new_text.as_str());
        let set = udiff::diff(&path, &old, &new, diff.old_text.is_none());
        let mut offsets = Vec::new();
        if show_path {
            lines.line(
                &ned_platform::path::relative(dir, &diff.path),
                style.map(|s| s.faces().file_heading),
            );
            offsets.push([0, 0]);
        }
        for file in &set.files {
            for hunk in &file.hunks {
                let mut old = crate::review::model::first_line(hunk.old);
                let mut new = crate::review::model::first_line(hunk.new);
                let mut replacement = old;
                offsets.push([old, new]);
                let header = String::from_utf8_lossy(file.hunk_header(hunk));
                lines.line(header.trim_end(), style.map(DiffStyle::hunk_heading_face));
                for line in file.hunk_lines(hunk) {
                    if cancel.is_cancelled() {
                        return lines;
                    }
                    let face = style.and_then(|s| s.line_face(line.kind)).or(match line.kind {
                        LineKind::Added => faces.map(|f| f.added_line),
                        LineKind::Removed => faces.map(|f| f.removed_line),
                        _ => None,
                    });
                    let text = String::from_utf8_lossy(line.text);
                    lines.styled(&buffer::multiline(text.strip_suffix('\r').unwrap_or(&text)), face);
                    match line.kind {
                        LineKind::Context => {
                            offsets.push([old, new]);
                            old += 1;
                            new += 1;
                            replacement = old;
                        }
                        LineKind::Removed => {
                            lines.removed += 1;
                            offsets.push([old, new]);
                            old += 1;
                        }
                        // In the original file, pair additions with the removed run.
                        LineKind::Added => {
                            lines.added += 1;
                            offsets.push([replacement, new]);
                            new += 1;
                            if replacement + 1 < old {
                                replacement += 1;
                            }
                        }
                        LineKind::NoNewline => offsets.push(*offsets.last().unwrap_or(&[old, new])),
                    }
                }
            }
        }
        lines.preview.push(visit::Edit {
            path: diff.path,
            line,
            snippets: [
                Arc::from(diff.old_text.unwrap_or_default()),
                Arc::from(diff.new_text),
            ],
            offsets: offsets.into(),
        });
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(id: &str, name: &str, kind: Option<PermissionOptionKind>) -> PermissionChoice {
        PermissionChoice {
            id: PermissionOptionId::new(id),
            name: name.to_owned(),
            kind,
            kind_name: kind.map_or("sometimes".to_owned(), |kind| format!("{kind:?}")),
        }
    }

    #[test]
    fn a_decision_picks_the_only_option_of_its_kind() {
        use PermissionOptionKind::{AllowAlways, AllowOnce, RejectAlways, RejectOnce};
        let options = [
            option("yes", "Yes", Some(AllowOnce)),
            option("a", "Always here", Some(AllowAlways)),
            option("b", "Always", Some(AllowAlways)),
            option("no", "No", Some(RejectOnce)),
            option("never", "Never", Some(RejectAlways)),
            option("odd", "Sometimes", None),
        ];
        let picks = |options: &[PermissionChoice], call, modes: &[Arc<str>]| {
            [Decision::Allow, Decision::AllowSession, Decision::Deny]
                .map(|decision| direct(options, call, modes, decision).map(|i| options[i].id.0.to_string()))
        };
        let some = |id: &str| Some(id.to_owned());
        assert_eq!(
            picks(&options, ToolKind::Edit, &[]),
            [some("yes"), None, some("no")],
            "two of a kind are picked from a list"
        );
        assert_eq!(
            picks(&options, ToolKind::SwitchMode, &[]),
            [None, None, some("no")],
            "a change of mode is allowed only by picking it"
        );
        assert_eq!(
            picks(&options[..2], ToolKind::Edit, &[Arc::from("a")]),
            [some("yes"), None, None],
            "an option that names a mode of the agent's"
        );
        assert_eq!(
            picks(&options[4..], ToolKind::Edit, &[]),
            [None, None, None],
            "refusing for good is only ever picked"
        );
    }

    #[test]
    fn each_option_has_a_label_of_its_own() {
        use PermissionOptionKind::{AllowAlways, AllowOnce, RejectOnce};
        let options = [
            option("yes", "Yes", Some(AllowOnce)),
            option("always", "Yes", Some(AllowAlways)),
            option("again", "Yes", Some(AllowAlways)),
            option("no", "No\u{1b}[2J", Some(RejectOnce)),
        ];
        let labels = labels(&options);
        assert_eq!(
            labels.iter().map(AsRef::as_ref).collect::<Vec<&str>>(),
            [
                "Yes (AllowOnce, yes)",
                "Yes (AllowAlways, always)",
                "Yes (AllowAlways, again)",
                "No\\u{1b}[2J"
            ]
        );
    }
}
