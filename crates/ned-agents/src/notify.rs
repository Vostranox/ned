// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! How ned tells the user a session needs their attention.
//! A blocked session's notice persists until acknowledged, dismissed or unblocked.
//! A new request while blocked replaces it.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, FaceId, SessionId, TimerId, ViewId};
use ned_complete::session::pick_row;
use ned_complete::source::Candidate;
use ned_core::buffer::state as buffer_state;
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::invocation::Invocation;
use ned_core::decor::icon::SHARED;
use ned_core::event::bus::BufferKinds;
use ned_core::event::kinds::EventKind;
use ned_core::face::{FaceSpec, palette_face};
use ned_core::keymap::describe::KeyNames;
use ned_core::option::opt;
use ned_core::prompt::Asker;
use ned_core::prompt::notify::{self as notice, Action, Level, NoticeId, Notification};
use ned_core::redisplay::modeline::{
    AgentDots, MarkState, MarkStates, SegmentCx, Span, define_mark_states, define_rust_segment, icon_text,
};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Value};
use ned_core::view::Tab;
use ned_core::view::float::{self, FloatAnchor};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::{Icon, IconShape};
use ned_platform::notify::{Note, Urgency};
use ned_proc::ExitInfo;
use ned_text::Text;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use unicode_width::UnicodeWidthStr;

use crate::claude::{hooks, ide_server};
use crate::session::{AgentSession, AgentState, Surface};
use crate::{acp, arbiter, context, hub, list_buffer, live, live_panel};

ned_core::declare_options! {
    /// Show agent dots and the eye when Claude shares the current selection.
    pub MODELINE: bool = "modeline.agents", default true, scopes GLOBAL, flags PERSIST, example false;
}

const BANNER_BUFFER: &str = "agent-banner";

pub const DESKTOP_INTERVAL: Duration = Duration::from_secs(10);

const SENT_KEPT: usize = 32;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Faces {
    pub(crate) blocked: FaceId,
    pub(crate) blocked_mark: FaceId,
    pub(crate) error: FaceId,
    pub(crate) done: FaceId,
    pub(crate) working: FaceId,
    pub(crate) spinner: FaceId,
    pub(crate) outside_spinner: FaceId,
    pub(crate) idle: FaceId,
    pub(crate) unknown: FaceId,
    pub(crate) name: FaceId,
    pub(crate) header: FaceId,
    pub(crate) muted: FaceId,
}

impl Faces {
    /// Waiting dots share the tab tint, which keeps the bar's own background.
    fn mark(&self, state: AgentState) -> FaceId {
        if state == AgentState::Blocked {
            self.blocked_mark
        } else {
            self.of(state)
        }
    }

    pub(crate) fn of(&self, state: AgentState) -> FaceId {
        match state {
            AgentState::Blocked => self.blocked,
            AgentState::Done => self.done,
            AgentState::Error => self.error,
            AgentState::Working => self.working,
            AgentState::Idle => self.idle,
            AgentState::Unknown => self.unknown,
        }
    }
}

pub(crate) fn faces(ed: &Editor) -> Option<Faces> {
    ed.ext.get::<Faces>().copied()
}

pub fn glyph(state: AgentState) -> char {
    match state {
        AgentState::Blocked => '●',
        AgentState::Done => '✓',
        AgentState::Error => '×',
        AgentState::Working => '◐',
        AgentState::Idle => '○',
        AgentState::Unknown => '⋯',
    }
}

/// Called off the core.
#[derive(Clone)]
pub struct DesktopSink(pub Arc<dyn Fn(Note) + Send + Sync>);

impl Default for DesktopSink {
    fn default() -> Self {
        DesktopSink(Arc::new(|note: Note| {
            if let Err(err) = ned_platform::notify::show(&note) {
                tracing::debug!(target: "ned_agents", "desktop notification: {err}");
            }
        }))
    }
}

pub fn set_desktop(ed: &mut Editor, sink: DesktopSink) {
    attention(ed).sink = sink;
}

/// A request's detail can change. The session name is resolved when shown.
#[derive(Clone)]
struct Announcement {
    mark: char,
    action: &'static str,
    detail: String,
    urgency: Urgency,
}

impl Announcement {
    fn text(&self, label: &str) -> String {
        let mut line = format!("{} {label} {}", self.mark, self.action);
        if !self.detail.is_empty() {
            line.push_str(": ");
            line.push_str(&self.detail);
        }
        line
    }

    fn deliver(&self, cx: &mut Cx<'_>, id: SessionId) {
        if let Some(label) = hub::name_of(cx.editor(), id) {
            send(
                cx,
                Note::new(&format!("{label} {}", self.action), &self.detail, self.urgency),
            );
        }
    }
}

struct Pending {
    last: Instant,
    held: Option<Announcement>,
    timer: Option<TimerId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// The agent's standing approval option (\[agents.allow_always]).
    AllowSession,
    Deny,
}

struct Banner {
    view: ViewId,
    buffer: BufferId,
    window: ViewId,
    width: usize,
    text: Arc<str>,
    /// End of the task in the rendered line, absent if the task was clipped.
    task_end: Option<usize>,
}

#[derive(Default)]
struct Attention {
    /// Keep the announcement to update its text on rename.
    notices: FxHashMap<SessionId, (NoticeId, Announcement)>,
    banners: FxHashMap<SessionId, Vec<Banner>>,
    /// The request generation already announced for each blocked session.
    announced: FxHashMap<SessionId, u64>,
    desktop: FxHashMap<SessionId, Pending>,
    sink: DesktopSink,
    sent: VecDeque<Note>,
}

fn attention(ed: &mut Editor) -> &mut Attention {
    ed.ext.get_or_default::<Attention>()
}

pub fn sent(ed: &Editor) -> Vec<Note> {
    ed.ext
        .get::<Attention>()
        .map(|a| a.sent.iter().cloned().collect())
        .unwrap_or_default()
}

pub(crate) fn state_changed(cx: &mut Cx<'_>, session: &AgentSession, previous: AgentState) {
    buffer_state::state_changed(cx);
    if previous == AgentState::Blocked {
        dismiss(cx.editor(), session.id);
    } else if previous.wants_attention() {
        acknowledge(cx.editor(), session.id);
    }
    match session.state {
        AgentState::Blocked => blocked(cx, session),
        AgentState::Error => announce(
            cx,
            session,
            Announcement {
                mark: '✗',
                action: "failed",
                detail: session.reason.as_deref().unwrap_or("turn failed").to_owned(),
                urgency: Urgency::Critical,
            },
            Level::Error,
        ),
        AgentState::Done if !session.seen => {
            let (action, detail, level) = match session.stop_reason() {
                Some("cancelled") => ("cancelled", String::new(), Level::Warning),
                Some(why) => ("stopped", why.to_owned(), Level::Warning),
                None => ("finished", String::new(), Level::Info),
            };
            announce(
                cx,
                session,
                Announcement {
                    mark: glyph(session.indicator()),
                    action,
                    detail,
                    urgency: Urgency::Normal,
                },
                level,
            );
        }
        _ => {}
    }
}

fn logging_in(ed: &Editor, id: SessionId) -> bool {
    use acp::session::Phase;
    hub::acp_ref(ed, id).is_some_and(|link| matches!(link.phase, Phase::LoggingIn | Phase::LoginTerminal(_)))
}

fn blocked(cx: &mut Cx<'_>, session: &AgentSession) {
    // Login already has its own question or terminal.
    if logging_in(cx.editor(), session.id) {
        return;
    }
    let why = session.reason.as_deref().unwrap_or("waiting");
    attention(cx.editor())
        .announced
        .insert(session.id, session.request);
    show_banners(cx.editor(), session, true);
    announce(
        cx,
        session,
        Announcement {
            mark: glyph(AgentState::Blocked),
            action: "needs you",
            detail: why.to_owned(),
            urgency: Urgency::Normal,
        },
        Level::Warning,
    );
}

fn announce(cx: &mut Cx<'_>, session: &AgentSession, event: Announcement, level: Level) {
    let text = event.text(&session.name(cx.editor()));
    if selected(cx.editor(), session) {
        notice::log(cx.editor(), &text, level);
        return;
    }
    let sticky = session.state == AgentState::Blocked;
    let shown = notice::notify(
        cx,
        Notification {
            text: text.into(),
            level,
            actions: if session.state == AgentState::Done || session.surface.buffer().is_none() {
                Vec::new()
            } else {
                vec![show_action(session.id)]
            },
            sticky,
            echo_once: sticky,
        },
    );
    if let Some(id) = shown {
        attention(cx.editor())
            .notices
            .insert(session.id, (id, event.clone()));
    }
    desktop(cx, session.id, event);
}

/// Announce each request once. A later description keeps the same notice and desktop timer.
pub(crate) fn reason_changed(cx: &mut Cx<'_>, session: &AgentSession) {
    if session.state != AgentState::Blocked {
        return;
    }
    let ed = cx.editor();
    if attention(ed).announced.get(&session.id) == Some(&session.request) {
        let detail = session.reason.as_deref().unwrap_or("waiting");
        let label = session.name(ed);
        let a = attention(ed);
        if let Some(note) = a.desktop.get_mut(&session.id).and_then(|p| p.held.as_mut()) {
            detail.clone_into(&mut note.detail);
        }
        if let Some((id, event)) = a.notices.get_mut(&session.id)
            && event.detail != detail
        {
            detail.clone_into(&mut event.detail);
            let (id, text) = (*id, event.text(&label));
            notice::update_text(ed, id, text);
        }
        show_banners(ed, session, false);
        return;
    }
    acknowledge(cx.editor(), session.id);
    blocked(cx, session);
}

pub(crate) fn ended(cx: &mut Cx<'_>, session: &AgentSession, exit: Option<ExitInfo>) {
    buffer_state::state_changed(cx);
    let ed = cx.editor();
    dismiss(ed, session.id);
    hooks::forget_reply(ed, session.id);
    context::forget(ed, session.id);
    attention(ed).desktop.remove(&session.id);
    let Some(exit) = exit.filter(|info| !info.success()) else {
        return;
    };
    let failure = ned_term::lifecycle::how_it_ended(&exit);
    let label = session.name(cx.editor());
    if selected(cx.editor(), session) {
        notice::log(cx.editor(), &format!("{label}: {failure}"), Level::Error);
        return;
    }
    notice::notify(
        cx,
        Notification {
            text: Arc::from(format!("{label}: {failure}").as_str()),
            level: Level::Error,
            actions: Vec::new(),
            sticky: false,
            echo_once: false,
        },
    );
    // The session's last note skips the rate limit, which would keep an entry for a session that is gone.
    if desktop_wanted(cx.editor()) {
        send(
            cx,
            Note::new(&format!("{label}: {failure}"), "", Urgency::Critical),
        );
    }
}

fn show_action(id: SessionId) -> Action {
    Action {
        label: Arc::from("show"),
        run: Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
            let ed = cx.editor();
            let b = hub::surface_of(ed, id)
                .and_then(|s| s.buffer())
                .ok_or_else(hub::gone)?;
            let frame = ed.focused_frame().ok_or_else(hub::gone)?;
            live::visit(cx, frame, b)?;
            Ok(Value::Nil)
        })),
    }
}

fn selected(ed: &Editor, session: &AgentSession) -> bool {
    session.surface.buffer().is_some_and(|b| hub::looking_at(ed, b))
}

pub(crate) fn acknowledge(ed: &mut Editor, id: SessionId) {
    if let Some((shown, _)) = attention(ed).notices.remove(&id) {
        notice::acknowledge(ed, shown);
    }
    if let Some(p) = attention(ed).desktop.get_mut(&id) {
        p.held = None;
        if let Some(timer) = p.timer.take() {
            ed.timers.cancel(timer);
        }
    }
}

fn dismiss(ed: &mut Editor, id: SessionId) {
    attention(ed).announced.remove(&id);
    acknowledge(ed, id);
    for banner in attention(ed).banners.remove(&id).unwrap_or_default() {
        close_banner(ed, banner);
    }
}

fn close_banner(ed: &mut Editor, banner: Banner) {
    float::close(ed, banner.view);
    ed.kill_buffer(banner.buffer);
}

/// The full banner and the end of the question, before the hint.
fn banner_text(ed: &mut Editor, session: &AgentSession) -> (Arc<str>, usize) {
    let what = session.reason.as_deref().unwrap_or("waiting");
    let mut text = format!(
        "{} {} needs you: {what}",
        glyph(AgentState::Blocked),
        session.name(ed)
    );
    let end = text.len();
    let hint = answer_hint(ed, session);
    if !hint.is_empty() {
        text.push_str(" — ");
        text.push_str(&hint);
    }
    (text.into(), end)
}

fn answer_hint(ed: &mut Editor, session: &AgentSession) -> String {
    if !matches!(session.surface, Surface::Acp(_)) {
        return "answer in the terminal".to_owned();
    }
    let Some(view) = ed.focused_frame().and_then(|f| ed.focused_view(f)) else {
        return String::new();
    };
    let Some(buffer) = ed.views.get(view).map(|v| v.buffer) else {
        return String::new();
    };
    let banners = matches!(addressed(ed, view, buffer), Ok(None));
    match acp::permission::open(ed, session.id) {
        Some(question) if banners => acp::permission::banner_hint(&mut KeyNames::here(ed), question),
        Some(_) => String::new(),
        None if acp::elicitation::waiting(ed, session.id) => "answer in the conversation".to_owned(),
        None => "answer in its proposal".to_owned(),
    }
}

/// If the selected window shows the request, its own dialog suffices.
fn windows_showing(ed: &Editor, buffer: BufferId) -> Vec<ViewId> {
    let Some(frame) = ed
        .focused_frame()
        .and_then(|f| ed.frames.get(f))
        .filter(|f| f.focused)
    else {
        return Vec::new();
    };
    let Some(tab) = frame.tab() else {
        return Vec::new();
    };
    if hub::looking_at(ed, buffer) {
        return Vec::new();
    }
    let mut windows = tab.windows();
    windows.retain(|v| ed.views.get(*v).is_some_and(|view| view.buffer == buffer));
    windows
}

fn clip(text: &str, cols: usize) -> Cow<'_, str> {
    if text.width() <= cols {
        return Cow::Borrowed(text);
    }
    Cow::Owned(crate::list::row::with_ellipsis(text, cols))
}

// A frame resize updates the view layout without changing the split tree.
fn resize_banners(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(attention) = ed.ext.get::<Attention>() else {
        return;
    };
    let resized: SmallVec<[SessionId; 2]> = attention
        .banners
        .iter()
        .filter_map(|(id, banners)| {
            banners
                .iter()
                .any(|b| b.width != window_width(ed, b.window))
                .then_some(*id)
        })
        .collect();
    for id in resized {
        if let Some(session) = hub::session(ed, id) {
            show_banners(ed, &session, false);
        }
    }
}

fn window_width(ed: &Editor, window: ViewId) -> usize {
    ed.views
        .get(window)
        .map_or(0, |v| v.layout.params().text_cols as usize)
}

/// Shorten the reason first to leave room for the answer hint. Zero means the width is unknown.
fn fitted(session: &AgentSession, text: &str, cols: usize) -> String {
    if cols == 0 || text.width() <= cols {
        return text.to_owned();
    }
    let what = session.reason.as_deref().unwrap_or("waiting");
    let fixed = text.width().saturating_sub(what.width());
    let room = cols.saturating_sub(fixed).max(8);
    let shorter = text.replacen(what, &clip(what, room), 1);
    clip(&shorter, cols).into_owned()
}

fn show_banners(ed: &mut Editor, session: &AgentSession, fresh: bool) {
    if logging_in(ed, session.id) {
        return;
    }
    let (Some(buffer), Some(frame)) = (session.surface.buffer(), ed.focused_frame()) else {
        return;
    };
    let windows = windows_showing(ed, buffer);
    let (text, end) = banner_text(ed, session);
    let mut kept = Vec::new();
    for banner in attention(ed).banners.remove(&session.id).unwrap_or_default() {
        if !fresh
            && banner.text == text
            && windows.contains(&banner.window)
            && banner.width == window_width(ed, banner.window)
        {
            kept.push(banner);
        } else {
            close_banner(ed, banner);
        }
    }
    let border = faces(ed).map(|f| f.blocked);
    for window in windows {
        if kept.iter().any(|b| b.window == window) {
            continue;
        }
        let width = window_width(ed, window);
        let shown = fitted(session, &text, width);
        let b = ed.create_buffer(
            BufferSpec::new(BANNER_BUFFER, BufferKind::Special)
                .internal("banner")
                .with_text(Text::from(shown.as_str()))
                .with_flags(BufferFlags::READ_ONLY),
        );
        let cols = u16::try_from(shown.width()).unwrap_or(u16::MAX);
        let anchor = FloatAnchor::View;
        let Some(view) = float::open_sized(ed, frame, b, anchor, anchor.default_z(), (cols, 1)) else {
            ed.kill_buffer(b);
            continue;
        };
        if let Some(fl) = ed
            .frames
            .get_mut(frame)
            .and_then(|f| f.floats.iter_mut().find(|fl| fl.view == view))
        {
            fl.origin = Some(window);
            fl.border = border;
        }
        kept.push(Banner {
            view,
            buffer: b,
            window,
            width,
            text: Arc::clone(&text),
            task_end: (width != 0 && shown.starts_with(&text[..end])).then_some(end),
        });
    }
    if !kept.is_empty() {
        attention(ed).banners.insert(session.id, kept);
    }
}

fn renamed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(buffer) = args.first().and_then(Value::as_buffer) {
        let updates: Vec<_> = hub::each(ed)
            .filter(|s| s.surface.buffer() == Some(buffer))
            .filter_map(|s| {
                let (notice, event) = ed.ext.get::<Attention>()?.notices.get(&s.id)?;
                Some((*notice, event.text(&s.name(ed))))
            })
            .collect();
        for (id, text) in updates {
            notice::update_text(ed, id, text);
        }
    }
    follow(cx, args)
}

fn follow(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let blocked: SmallVec<[AgentSession; 2]> = hub::each(ed)
        .filter(|s| s.state == AgentState::Blocked && s.surface.buffer().is_some())
        .cloned()
        .collect();
    for session in &blocked {
        show_banners(ed, session, false);
    }
    Ok(Value::Nil)
}

/// A conversation or an agent row owns its keys even after its question
/// vanishes. Elsewhere only visible banners can take an answer.
pub(crate) fn addressed(
    ed: &mut Editor,
    view: ViewId,
    buffer: BufferId,
) -> Result<Option<SessionId>, CmdError> {
    if let Some(id) = hub::target_at(ed, view, buffer)? {
        // A terminal's own questions can only be answered through the PTY.
        return Ok((hub::surface_of(ed, id) != Some(Surface::Terminal(buffer))).then_some(id));
    }
    if let Some(entry) = live_panel::at(ed, view) {
        entry.check(ed)?;
        return Ok(entry.agent);
    }
    Ok(None)
}

fn banner<'e>(ed: &'e Editor, inv: &Invocation, id: SessionId) -> Option<&'e Banner> {
    // Focus and layout changes take effect before the events that update banners.
    let banners = ed.ext.get::<Attention>()?.banners.get(&id)?;
    if ed.focused_frame() != Some(inv.frame) || ed.focused_view(inv.frame) != Some(inv.view) {
        return None;
    }
    let frame = ed.frames.get(inv.frame)?;
    let windows = windows_showing(ed, hub::surface_of(ed, id)?.buffer()?);
    banners
        .iter()
        .filter(|b| {
            windows.contains(&b.window)
                && ed.views.get(b.view).is_some_and(|v| v.buffer == b.buffer)
                && frame
                    .floats
                    .iter()
                    .any(|f| f.view == b.view && f.origin == Some(b.window))
        })
        .max_by_key(|b| b.width)
}

// A reconnect can reuse a session and restart the question numbers.
fn banner_question(ed: &Editor, inv: &Invocation, id: SessionId) -> Option<(u64, u64)> {
    banner(ed, inv, id)?;
    acp::permission::identity(ed, id)
}

pub(crate) fn full_banner(ed: &Editor, inv: &Invocation, id: SessionId) -> Option<ViewId> {
    let b = banner(ed, inv, id)?;
    (b.task_end.is_some() && b.width == window_width(ed, b.window)).then_some(b.window)
}

pub(crate) fn banner_task(ed: &Editor, id: SessionId, window: ViewId) -> Option<(ViewId, usize)> {
    let banners = ed.ext.get::<Attention>()?.banners.get(&id)?;
    let b = banners
        .iter()
        .find(|b| b.window == window && b.width == window_width(ed, window))?;
    Some((b.view, b.task_end?))
}

pub(crate) fn answer_here(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    id: SessionId,
    decision: Option<Decision>,
) -> CmdResult {
    let ed = cx.editor();
    let session = hub::session_ref(ed, id).ok_or_else(hub::gone)?;
    let row = list_buffer::target_at(ed, inv.view, inv.buffer);
    if row.is_some_and(|r| r.session != id || r.request != session.request) {
        return Err(acp::permission::no_longer(ed, id));
    }
    let label = session.name(ed);
    if session.state != AgentState::Blocked {
        return Err(CmdError::user(format!("{label} waits for no answer")));
    }
    if logging_in(ed, id) {
        if decision.is_none() && acp::auth::request_login(ed, id) {
            return Ok(());
        }
        return Err(CmdError::user(format!("{label} is waiting for login")));
    }
    if !matches!(session.surface, Surface::Acp(_)) {
        let hint = if row.is_some() {
            " (\\<agent-list>\\[list.visit] shows it)"
        } else {
            ""
        };
        return Err(CmdError::user(format!(
            "{label} asks in its terminal: answer there{hint}"
        )));
    }
    if acp::permission::open(ed, id).is_none()
        && let Some(b) = live::waiting_buffer(ed, session)
        && session.surface.buffer() != Some(b)
    {
        return live::visit(cx, inv.frame, b);
    }
    if acp::elicitation::waiting(ed, id) {
        if decision.is_some() {
            return Err(CmdError::user("Choose an answer in the conversation"));
        }
        return acp::elicitation::answer(cx, inv, id);
    }
    acp::permission::answer(cx, inv, id, decision)
}

async fn decide(core: AsyncCx, inv: Invocation, decision: Option<Decision>) -> CmdResult {
    // One physical press can outlast several questions.
    if inv.press.as_ref().is_some_and(|key| key.repeat) {
        return Ok(());
    }
    let pick = core.update(|cx| {
        let ed = cx.editor();
        if ed.focused_frame() != Some(inv.frame)
            || ed.focused_view(inv.frame) != Some(inv.view)
            || ed
                .views
                .get(inv.view)
                .is_none_or(|view| view.buffer != inv.buffer)
        {
            return Err(CmdError::Cancelled);
        }
        if let Some(id) = addressed(ed, inv.view, inv.buffer)? {
            return answer_here(cx, &inv, id, decision).map(|()| None);
        }
        let questions: Vec<_> = list_buffer::by_attention(ed)
            .into_iter()
            .filter_map(|s| Some((s, banner_question(ed, &inv, s.id)?)))
            .collect();
        match questions.as_slice() {
            [] => {
                if let Some(id) = hub::for_buffer(ed, inv.buffer)
                    .filter(|s| s.state == AgentState::Blocked)
                    .map(|s| s.id)
                {
                    return answer_here(cx, &inv, id, decision).map(|()| None);
                }
                live::jump(cx, &inv, live::Jump::Question(decision)).map(|()| None)
            }
            [(s, _)] => {
                let id = s.id;
                acp::permission::answer(cx, &inv, id, decision).map(|()| None)
            }
            _ => {
                let (questions, rows): (Vec<_>, Vec<_>) = questions
                    .into_iter()
                    .map(|(s, key)| {
                        let row =
                            Candidate::new(s.name(ed)).with_annotation(s.reason.clone().unwrap_or_default());
                        ((s.id, key), row)
                    })
                    .unzip();
                Ok(Some((questions, rows)))
            }
        }
    })??;
    let Some((questions, rows)) = pick else {
        return Ok(());
    };
    let index = pick_row(&core, Asker::of(&inv), "Agent: ", rows).await?;
    let (id, key) = questions[index];
    core.update(|cx| {
        let ed = cx.editor();
        if ed
            .views
            .get(inv.view)
            .is_none_or(|view| view.buffer != inv.buffer)
            || addressed(ed, inv.view, inv.buffer)?.is_some()
            || banner_question(ed, &inv, id) != Some(key)
        {
            return Err(acp::permission::no_longer(ed, id));
        }
        acp::permission::answer(cx, &inv, id, decision)
    })?
}

fn desktop_wanted(ed: &Editor) -> bool {
    let on = ned_core::option::opt(ed, notice::DESKTOP, BufferId::default(), ViewId::default());
    on && !ed.frames.values().any(|f| f.focused)
}

fn desktop(cx: &mut Cx<'_>, id: SessionId, note: Announcement) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    if !desktop_wanted(ed) {
        return;
    }
    let pending = attention(ed).desktop.get_mut(&id);
    match pending {
        Some(p) if now < p.last + DESKTOP_INTERVAL => {
            p.held = Some(note);
            if p.timer.is_none() {
                let due = p.last + DESKTOP_INTERVAL;
                let fire = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
                    release(cx, id);
                    Ok(Value::Nil)
                }));
                let timer = ed.timers.add(due, None, fire);
                if let Some(p) = attention(ed).desktop.get_mut(&id) {
                    p.timer = Some(timer);
                }
            }
        }
        _ => {
            attention(ed).desktop.insert(
                id,
                Pending {
                    last: now,
                    held: None,
                    timer: None,
                },
            );
            note.deliver(cx, id);
        }
    }
}

fn release(cx: &mut Cx<'_>, id: SessionId) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let still_wanted = desktop_wanted(ed);
    let Some(p) = attention(ed).desktop.get_mut(&id) else {
        return;
    };
    p.timer = None;
    let Some(note) = p.held.take() else {
        return;
    };
    if still_wanted {
        p.last = now;
        note.deliver(cx, id);
    }
}

fn send(cx: &mut Cx<'_>, note: Note) {
    let rt = cx.services().rt.clone();
    let a = attention(cx.editor());
    if a.sent.len() == SENT_KEPT {
        a.sent.pop_front();
    }
    a.sent.push_back(note.clone());
    let sink = a.sink.clone();
    drop(rt.spawn_blocking(move || (sink.0)(note)));
}

pub(crate) fn on_bar(ed: &Editor) -> bool {
    opt(ed, MODELINE, BufferId::default(), ViewId::default())
}

fn segment(cx: &SegmentCx<'_>) -> Vec<Span> {
    let ed = cx.editor;
    let (Some(faces), Some(eye)) = (faces(ed), icon_text(ed, SHARED)) else {
        return Vec::new();
    };
    if !on_bar(ed) || !sharing_here(cx) {
        return Vec::new();
    }
    vec![Span::new(eye, &[faces.muted])]
}

fn dot_state(s: &AgentSession) -> Option<&'static str> {
    match s.state {
        AgentState::Blocked => Some("waiting"),
        AgentState::Working | AgentState::Error => Some(s.state.name()),
        AgentState::Done if !s.seen => Some("done"),
        _ => None,
    }
}

fn agent_dots(ed: &Editor) -> AgentDots {
    let mut sessions = hub::each(ed).peekable();
    if sessions.peek().is_none() || !on_bar(ed) {
        return AgentDots::default();
    }
    let Some(faces) = faces(ed) else {
        return AgentDots::default();
    };
    let enabled = opt(ed, live::AGENT_STATES, BufferId::default(), ViewId::default());
    dot_list(sessions, &enabled, faces)
}

fn dot_list<'a>(
    sessions: impl Iterator<Item = &'a AgentSession>,
    enabled: &[Arc<str>],
    faces: Faces,
) -> AgentDots {
    const LIMIT: usize = 6;
    let mut eligible: SmallVec<[_; LIMIT]> = sessions
        .filter(|s| dot_state(s).is_some_and(|state| enabled.iter().any(|n| &**n == state)))
        .collect();
    eligible.sort_unstable_by_key(|s| (s.started_at, s.created));
    let remaining = eligible.len().saturating_sub(LIMIT);
    let shown = eligible
        .into_iter()
        .take(LIMIT)
        .map(|s| (s.id, faces.mark(s.indicator())))
        .collect();
    AgentDots { shown, remaining }
}

fn agent_about(ed: &Editor, id: SessionId) -> Option<String> {
    let s = hub::session_ref(ed, id)?;
    let state = dot_state(s)?;
    let outside = if s.surface.buffer().is_none() {
        " · outside ned"
    } else {
        ""
    };
    if let Some(reason) = s.stop_reason() {
        return Some(format!("{} {reason} · click to visit", s.name(ed)));
    }
    let reason = s.reason.as_deref().map_or_else(String::new, |r| format!(": {r}"));
    Some(format!(
        "{} {state}{reason}{outside} · click to visit",
        s.name(ed)
    ))
}

/// Agents visible in the focused tab and acknowledged results don't mark background tabs.
fn tab_state(ed: &Editor, tab: &Tab) -> Option<MarkState> {
    if !on_bar(ed) || hub::each(ed).next().is_none() {
        return None;
    }
    let focused = ed
        .focused_frame()
        .and_then(|id| ed.frames.get(id))
        .filter(|f| f.focused);
    let current = focused.and_then(|f| f.tab());
    if current.is_some_and(|t| t.selected == tab.selected) {
        return None;
    }
    let visible: SmallVec<[BufferId; 4]> = current
        .into_iter()
        .flat_map(Tab::windows)
        .filter_map(|v| ed.views.get(v).map(|v| v.buffer))
        .collect();
    let mut sessions: SmallVec<[&AgentSession; 2]> = SmallVec::new();
    for view in tab.windows() {
        let Some(b) = ed.views.get(view).map(|v| v.buffer) else {
            continue;
        };
        let Some(s) = hub::for_buffer(ed, b) else { continue };
        if matches!(s.state, AgentState::Idle | AgentState::Unknown)
            || matches!(s.state, AgentState::Done | AgentState::Error) && s.seen
            || sessions.iter().any(|other| other.id == s.id)
            || visible.contains(&b)
        {
            continue;
        }
        sessions.push(s);
    }
    sessions.sort_by(|a, b| arbiter::attention_order(a, b));
    let state = sessions.first()?.indicator();
    let faces = faces(ed)?;
    Some(MarkState {
        face: Some(faces.mark(state)),
        about: sessions
            .iter()
            .map(|s| format!("{} {}", s.name(ed), s.stop_reason().unwrap_or(s.state.name())))
            .collect::<Vec<_>>()
            .join("   "),
    })
}

pub(crate) fn command_text(line: &str) -> String {
    line.chars()
        .take(80)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Keep five cells as a command crosses minute, hour and day boundaries.
fn command_clock(seconds: u64) -> String {
    let minutes = seconds / 60;
    let hours = minutes / 60;
    let days = hours / 24;
    if minutes < 100 {
        format!("{minutes:02}:{:02}", seconds % 60)
    } else if hours < 100 {
        format!("{hours:02}h{:02}", minutes % 60)
    } else if days < 100 {
        format!("{days:02}d{:02}", hours % 24)
    } else {
        format!("{days:4}d")
    }
}

fn terminal_state(ed: &Editor, b: BufferId) -> Option<buffer_state::BufferState> {
    let faces = faces(ed)?;
    let Some(session) = hub::for_buffer(ed, b) else {
        ned_term::manager::state(ed, b)?;
        let screen = ned_term::manager::full_screen_program(ed, b);
        let activity = ned_term::manager::activity(ed, b).filter(|_| screen.is_none());
        let mut clock = None;
        let state = |face, glyph, label| (face, (Icon::new("terminal-state", glyph, glyph), face), label);
        let (face, icon, label) = match activity {
            None => state(
                faces.idle,
                "○",
                screen.as_deref().map_or_else(|| "idle".to_owned(), command_text),
            ),
            Some(command) => match command.finished {
                Some((_, Some(0))) => state(faces.done, "✓", "exit 0".to_owned()),
                Some((_, Some(code))) => state(faces.error, "×", format!("exit {code}")),
                Some((_, None)) => state(faces.unknown, "–", "finished".to_owned()),
                None => {
                    let name = command_text(command.line.as_deref().unwrap_or("command"));
                    let elapsed = command_clock(command.started.map_or(0, |start| start.elapsed().as_secs()));
                    let label = format!("running {name} {elapsed}");
                    clock = Some(elapsed);
                    (faces.working, (Icon::SPINNER, faces.spinner), label)
                }
            },
        };
        let program = &ned_term::manager::launch_spec(ed, b)?.name;
        let label = if screen.is_some() || shows_kind(ed.buffers.get(b)?.name(), program) {
            label
        } else {
            format!("{program} {label}")
        };
        return Some(buffer_state::BufferState {
            project: None,
            task: None,
            face,
            icon: Some(icon),
            label,
            rank: 0,
            clock,
        });
    };
    let rank = match session.state {
        AgentState::Blocked => 4,
        AgentState::Error => 3,
        AgentState::Done => 2,
        AgentState::Working => 1,
        AgentState::Idle | AgentState::Unknown => 0,
    };
    let face = faces.of(session.indicator());
    let icon = match session.indicator() {
        AgentState::Working => (Icon::SPINNER, faces.spinner),
        state => (crate::list::row::icon(state), face),
    };
    Some(buffer_state::BufferState {
        project: session
            .project
            .as_deref()
            .map(|p| ned_core::project::root::display_name(ed, p)),
        task: crate::list::task(ed, session).filter(|_| session.state != AgentState::Error),
        face,
        icon: Some(icon),
        label: agent_status(session, ed.buffers.get(b)?.name()),
        rank,
        clock: None,
    })
}

pub(crate) fn shows_kind(name: &str, kind: &str) -> bool {
    ned_core::buffer::name::without_suffix(name).rsplit('/').next() == Some(kind)
}

pub(crate) fn agent_status(session: &AgentSession, name: &str) -> String {
    let state = match session.state {
        AgentState::Blocked => format!(
            "waiting: {}",
            session.wait_for.unwrap_or(crate::session::WaitFor::Input).name()
        ),
        AgentState::Error => format!("error: {}", session.reason.as_deref().unwrap_or("turn failed")),
        AgentState::Working if matches!(session.surface, Surface::Acp(_)) => {
            session.reason.as_deref().unwrap_or("working").to_owned()
        }
        other => session.stop_reason().unwrap_or(other.name()).to_owned(),
    };
    let state = state.lines().next().unwrap_or_default();
    if shows_kind(name, &session.kind) {
        state.to_owned()
    } else {
        format!("{} {state}", session.kind)
    }
}

fn sharing_here(cx: &SegmentCx<'_>) -> bool {
    let ed = cx.editor;
    if ide_server::server(ed).is_none() {
        return false;
    }
    let mut claude = hub::each(ed)
        .filter(|s| &*s.kind == "claude" && s.project.is_some())
        .peekable();
    if claude.peek().is_none() {
        return false;
    }
    let Some(project) = hub::project_of(ed, cx.view.directory(cx.buffer)) else {
        return false;
    };
    ide_server::sharing(ed, &project)
        && claude.any(|s| s.project.as_deref() == Some(project.as_path()) && ide_server::connected(ed, s.id))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let working = reg.face("agents-working", palette_face(Some("yellow"), None));
    let unknown = reg.face("agents-unknown", palette_face(Some("fg-dim"), None));
    let spinner = |colour| FaceSpec {
        inherit: smallvec::smallvec![colour],
        icon: Some(IconShape::Spinner),
        ..FaceSpec::default()
    };
    let faces = Faces {
        blocked: reg.face("agents-blocked", palette_face(Some("red"), Some("bg-red"))),
        error: reg.face("agents-error", palette_face(Some("red"), None)),
        done: reg.face("agents-done", palette_face(Some("green"), None)),
        working,
        spinner: reg.face("agents-spinner", spinner(working)),
        outside_spinner: reg.face("agents-spinner-outside", spinner(unknown)),
        idle: reg.face("agents-idle", palette_face(Some("cyan"), None)),
        unknown,
        name: reg.face("agents-name", palette_face(Some("accent"), None)),
        header: reg.face("agents-header", palette_face(None, Some("bg-alt"))),
        blocked_mark: reg.face("agents-blocked-mark", palette_face(Some("red"), None)),
        muted: ned_core::face::ensure_face(reg.editor(), "modeline-muted"),
    };
    reg.extension(faces);
    reg.extension(Attention::default());
    install_options(reg)?;
    define_rust_segment(reg, "agents", segment);
    define_mark_states(
        reg,
        MarkStates {
            agent_dots,
            agent_about,
            tab: tab_state,
            space: |_, _, _| None,
            loose: |_, _| None,
            show_loose: None,
        },
    );
    buffer_state::define_buffer_state(reg, terminal_state);
    reg.background("agents.resize_banners", resize_banners);
    for kind in [
        EventKind::ViewBufferChanged,
        EventKind::LayoutChanged,
        EventKind::BufferRenamed,
        EventKind::CommandPost,
        EventKind::FocusChanged,
    ] {
        let callback = if kind == EventKind::BufferRenamed {
            renamed
        } else {
            follow
        };
        crate::subscribe_global(reg, kind, BufferKinds::all(), callback);
    }
    let commands: [(&str, &str, Handler); 4] = [
        (
            "agents.answer",
            "Choose the option at point in an ACP form or permission request. From the prompt, go to the first option or show a pending login question. Keep the draft.",
            Handler::Async(|core, inv, _| Box::pin(decide(core, inv, None))),
        ),
        (
            "agents.allow",
            "Allow an ACP request once. From a place that does not show the question, go to it.",
            Handler::Async(|core, inv, _| Box::pin(decide(core, inv, Some(Decision::Allow)))),
        ),
        (
            "agents.allow_always",
            "Choose the always-allow option for an ACP request. From a place that does not show the question and its scope, go to it.",
            Handler::Async(|core, inv, _| Box::pin(decide(core, inv, Some(Decision::AllowSession)))),
        ),
        (
            "agents.deny",
            "Deny an ACP request once. From a place that does not show the question, go to it.",
            Handler::Async(|core, inv, _| Box::pin(decide(core, inv, Some(Decision::Deny)))),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_minutes_leave_the_name_and_status_in_place() {
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_core::view::side::style::{self, NAME, RowWidth};
        use ned_display::ViewContent;

        // Two fringe cells leave 32 text cells. Eleven are available for the name.
        let mut h = Harness::new(HarnessOpts {
            cols: 34,
            ..Default::default()
        })
        .expect("editor");
        let row = "  ?\u{a0} abcdefghijk";
        let (view, buf) = h.update(|cx| {
            let view = crate::first_prompt::tests::invocation(cx).view;
            let ed = cx.editor();
            let buf = ed.create_buffer(
                BufferSpec::scratch("row")
                    .with_flags(BufferFlags::NO_LINE_NUMBERS)
                    .with_text(Text::from(row)),
            );
            (ed.show_buffer(view, buf), buf)
        });
        let mut render = |seconds| {
            let clock = command_clock(seconds);
            h.update(|cx| {
                let metrics = cx.services().metrics.load_full();
                let ed = cx.editor();
                let width = RowWidth::of(ed, view, &metrics, false).expect("width");
                let mut decor = Vec::new();
                width.details(
                    &style::faces(ed).expect("faces"),
                    0,
                    row,
                    NAME,
                    ("make", "running", Some(&clock)),
                    &mut |d| decor.push(d),
                );
                let ns = ned_core::decor::namespace(ed, "row");
                ed.buffers
                    .get_mut(buf)
                    .expect("row")
                    .derived()
                    .decor
                    .replace(ns, None, decor);
            });
            let ViewContent::Text(text) = &h.snapshot().frames[0].views[0].content else {
                panic!("expected a text view");
            };
            let line = &text.rows[0];
            assert!(line.text.contains("abcdefghijk") && line.text.contains("running"));
            assert!(line.text.contains(&clock));
            (line.text.replace(&clock, "mm:ss"), line.runs.clone())
        };
        let before = render(599);
        assert_eq!(render(600), before);
        assert_eq!(render(6000), before);
    }

    fn block(cx: &mut Cx<'_>, id: SessionId, request: &str, reason: &str) {
        hub::report_request(
            cx,
            hub::StateReport {
                session: id,
                source: crate::session::StateSource::Hooks,
                state: AgentState::Blocked,
                reason: Some(reason.into()),
            },
            crate::session::WaitFor::Permission,
            Some(request.into()),
        )
        .expect("report");
    }

    #[test]
    fn a_terminal_defers_to_banners_but_an_idle_acp_conversation_keeps_its_keys() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let inv = crate::first_prompt::tests::invocation(cx);
            let terminal = hub::attach(cx, inv.buffer, "claude".into());
            assert_eq!(
                addressed(cx.editor(), inv.view, inv.buffer).expect("terminal"),
                None
            );
            hub::ended(cx, terminal, None);
            let id = hub::start_acp(cx, inv.buffer, "codex".into(), None, Default::default());
            assert_eq!(
                addressed(cx.editor(), inv.view, inv.buffer).expect("thread"),
                Some(id)
            );
        });
    }

    #[test]
    fn an_answer_shortcut_cannot_hand_the_next_key_to_a_waiting_terminal() {
        use crate::first_prompt::tests::invocation;

        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let (file, terminal) = h.update(|cx| {
            let inv = invocation(cx);
            let b = cx
                .editor()
                .create_buffer(BufferSpec::new("droid", BufferKind::Special));
            let id = hub::attach(cx, b, "droid".into());
            block(cx, id, "1", "Run this command?");
            (inv.buffer, b)
        });
        h.advance(Duration::from_secs(1));
        h.update(|cx| {
            let b = cx
                .editor()
                .create_buffer(BufferSpec::new("codex", BufferKind::Special));
            let id = hub::start_acp(cx, b, "codex".into(), None, Default::default());
            block(cx, id, "2", "Edit");
        });
        // The harness's installed commands use the library's Hub, separate from this test's.
        let inv = h.update(invocation);
        let result = h.run("agents.deny", move |core| decide(core, inv, Some(Decision::Deny)));
        assert!(matches!(result, Some(Err(CmdError::User(ref text)))
            if text.contains("asks in its terminal: answer there")));
        h.keys("RET");
        assert_eq!(h.update(|cx| hub::selected_buffer(cx.editor())), Some(file));
        assert_eq!(h.buffer("scratch"), "\n");
        h.update(|cx| {
            let inv = invocation(cx);
            live::jump(cx, &inv, live::Jump::Waiting).expect("visit the waiting terminal");
        });
        assert_eq!(h.update(|cx| hub::selected_buffer(cx.editor())), Some(terminal));
    }

    #[test]
    fn allow_after_a_focus_change_cannot_answer_the_old_frames_banner() {
        use crate::first_prompt::tests::invocation;
        use ned_core::server::{Frontend, open_new_frame};
        use ned_core::view::{Axis, ops};

        let Some((mut h, id, _, _)) = acp::session::tests::asking() else {
            return;
        };
        let terminal = h.update(|cx| {
            let thread = invocation(cx).view;
            let b = cx
                .editor()
                .create_buffer(BufferSpec::new("claude", BufferKind::Special));
            hub::attach(cx, b, "claude".into());
            let other = ops::split_showing(cx, thread, Axis::Vertical, true, None, b).expect("split");
            ops::select(cx.editor(), other).expect("terminal");
            b
        });
        h.advance(ned_core::prompt::choice::REST);
        h.run("allow", move |core| async move {
            let inv = core
                .update(|cx| {
                    follow(cx, &[]).expect("banner");
                    let here = invocation(cx);
                    assert!(banner_question(cx.editor(), &here, id).is_some());
                    open_new_frame(cx, Frontend::Gui, Some(terminal)).expect("frame");
                    let there = invocation(cx);
                    assert_ne!(there.frame, here.frame);
                    there
                })
                .expect("focus");
            // No event delivery between changing focus and the shortcut.
            decide(core, inv, Some(Decision::Allow))
                .await
                .expect("visit only");
        })
        .expect("answered synchronously");
        assert!(h.update(|cx| acp::permission::open(cx.editor(), id).is_some()));
    }

    #[test]
    fn a_banner_names_the_keys_that_answer() {
        let Some((mut h, id, _, _)) = acp::session::tests::asking() else {
            return;
        };
        h.update(|cx| {
            let ed = cx.editor();
            let question = acp::permission::open(ed, id).expect("question");
            let scratch = ed.buffers.by_name("scratch").expect("scratch");
            assert_eq!(
                acp::permission::banner_hint(&mut KeyNames::new(ed, scratch), question),
                "y allow   Y allow always   n deny in agents",
                "the list's keys, with no `·` between them"
            );
        });
    }

    #[test]
    fn previewing_an_agent_keeps_its_notice_until_a_visit() {
        use ned_core::list::Visit;

        for acp in [false, true] {
            let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
            h.update(|cx| {
                let b = cx
                    .editor()
                    .create_buffer(BufferSpec::new("codex", BufferKind::Special));
                let id = if acp {
                    hub::start_acp(cx, b, "codex".into(), None, Default::default())
                } else {
                    hub::attach(cx, b, "codex".into())
                };
                block(cx, id, "first", "Edit");
                let shown = attention(cx.editor()).notices[&id].0;
                crate::list_buffer::show(cx, id, Visit::Preview).expect("preview");
                assert!(notice::shown(cx.editor()).contains(&shown));
                assert!(!hub::session(cx.editor(), id).unwrap().seen);
                crate::list_buffer::show(cx, id, Visit::Here).expect("visit");
                assert!(!notice::shown(cx.editor()).contains(&shown));
                assert!(hub::session(cx.editor(), id).unwrap().seen);
            });
        }
    }

    #[test]
    fn a_more_specific_reason_updates_the_notice_and_the_waiting_desktop_note() {
        use crate::session::{StateSource, WaitFor};

        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let desktop = h.update(|cx| cx.editor().reg.options.id(notice::DESKTOP.name).unwrap());
        h.run("desktop", move |core| async move {
            core.set_option(desktop, ned_core::option::OptScope::Global, Value::Bool(true))
                .await
                .unwrap();
        });
        let id = h.update(|cx| {
            set_desktop(cx.editor(), DesktopSink(Arc::new(|_| {})));
            for frame in cx.editor().frames.values_mut() {
                frame.focused = false;
            }
            let id = hub::register_external(cx, "claude", "native", None);
            block(cx, id, "first", "Read");
            id
        });
        crate::first_prompt::tests::report(&mut h, id, AgentState::Working);
        h.update(|cx| {
            block(cx, id, "second", "Edit");
            let shown = notice::shown(cx.editor());
            let timer = attention(cx.editor()).desktop[&id].timer;
            assert!(timer.is_some());
            block(cx, id, "second", "Edit a.rs");
            for (source, reason) in [
                (StateSource::Hooks, None),
                (StateSource::Registry, Some("permission prompt".into())),
            ] {
                hub::report_request(
                    cx,
                    hub::StateReport {
                        session: id,
                        source,
                        state: AgentState::Blocked,
                        reason,
                    },
                    WaitFor::Permission,
                    None,
                )
                .unwrap();
                assert_eq!(
                    hub::session(cx.editor(), id).unwrap().reason.as_deref(),
                    Some("Edit a.rs")
                );
            }
            assert_eq!(notice::shown(cx.editor()), shown);
            assert_eq!(attention(cx.editor()).desktop[&id].timer, timer);
        });
        assert!(h.echo().unwrap().ends_with("Edit a.rs"));
        h.advance(DESKTOP_INTERVAL);
        let notes = h.update(|cx| sent(cx.editor()));
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[1].body, "Edit a.rs");
    }

    #[test]
    fn a_new_request_for_the_same_tool_is_announced() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let id = hub::register_external(cx, "claude", "native", None);
            block(cx, id, "first", "Edit");
            let first = attention(cx.editor()).announced[&id];
            block(cx, id, "first", "Edit");
            assert_eq!(attention(cx.editor()).announced[&id], first);
            block(cx, id, "second", "Edit");
            assert_eq!(attention(cx.editor()).announced[&id], first + 1);
            block(cx, id, "third", "permission prompt");
            assert_eq!(
                hub::session(cx.editor(), id).unwrap().reason.as_deref(),
                Some("permission prompt")
            );
        });
        let echo = h.echo().expect("permission notice");
        assert!(echo.contains("needs you") && !echo.contains("[show]"), "{echo}");
    }
}
