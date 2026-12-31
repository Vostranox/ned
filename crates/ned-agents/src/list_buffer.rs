// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The agents list keeps point on the same session across renames and state changes.

use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use futures_util::future::LocalBoxFuture;

use ned_base::{BufferId, ItemKey, ModeId, SessionId, SubId, ViewId, WireId};
use ned_core::buffer::provider::{BufferProvider, Refresh};
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::command::StaticPlace;
use ned_core::command::args::Args;
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::invocation::Invocation;
use ned_core::event::bus::{Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::kill::{KillEntry, kill_new};
use ned_core::list::table::{self, TABLE_ICONS};
use ned_core::list::{self, Item, ItemKind, ListBehavior, Target, Visit};
use ned_core::mode::{Detect, ModeDef, ModeKind, activate};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::section::keyed::{KeyedBlock, render_keyed};
use ned_core::session::restore;
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::display_rule::{Fit, POPUP_MAX_ROWS};
use ned_core::view::{DisplayAction, DisplayParams, WindowConfig, config, display_buffer, ops, side};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::MouseButton;
use ned_text::{HistoryPolicy, SelectionSet, SpanProps};
use rustc_hash::FxHasher;
use smallvec::SmallVec;

use crate::list::row::{self, Line, Paint, Row, Subject};
use crate::list::tick;
use crate::live_rows::Saved;
use crate::notify;
use crate::session::{AgentSession, AgentState, Surface};
use crate::{arbiter, context, hub};

pub const AGENTS_BUFFER: &str = "agents";

pub const AGENTS_MODE: &str = "agent-list";

const AGENTS_KIND: &str = "agents";

/// The list can render before any window reports its width.
const DEFAULT_WIDTH: usize = 80;

/// Changes during an asynchronous render require another pass with fresh rows.
#[derive(Default)]
struct Rendering {
    list: Option<BufferId>,
    running: bool,
    again: bool,
}

/// `current` is the session where the list was opened.
#[derive(Clone, Copy, Debug, Default)]
struct Shown {
    width: usize,
    next_age: Option<Instant>,
    current: Option<SessionId>,
}

pub(crate) fn list_id(ed: &Editor) -> Option<BufferId> {
    let id = ed.ext.get::<Rendering>()?.list?;
    ed.buffers.get(id)?.ext.get::<Shown>()?;
    Some(id)
}

struct AgentsProvider;

impl BufferProvider for AgentsProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move { render(&cx, buf).await.map(|_| ()) })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("the agent sessions")
    }
}

struct AgentsBehavior;

impl ListBehavior for AgentsBehavior {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move { cx.update(|cx| show_item(cx, buf, item, how))? })
    }

    fn click(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        button: MouseButton,
        clicks: u8,
    ) -> LocalBoxFuture<'static, Result<bool, CmdError>> {
        Box::pin(async move {
            if button != MouseButton::Left || clicks != 1 {
                return Ok(false);
            }
            cx.update(|cx| show_item(cx, buf, item, Visit::Here).map(|_| true))?
        })
    }
}

fn show_item(cx: &mut Cx<'_>, buf: BufferId, item: ItemKey, how: Visit) -> CmdResult {
    let ed = cx.editor();
    ed.flush(buf);
    let item = ed
        .buffers
        .get(buf)
        .and_then(|b| b.items.get(item))
        .ok_or_else(hub::gone)?;
    if let Some(row) = row_target(item) {
        let id = row.session;
        return show(cx, id, how);
    }
    let Some(Target::Buffer(b)) = item.target else {
        return Err(hub::gone());
    };
    match how {
        Visit::Preview => Err(hub::not_connected()),
        Visit::Here => show_here(cx, b),
        Visit::Other => list::target::show(cx, b, how).map(drop),
    }
}

fn show_here(cx: &mut Cx<'_>, b: BufferId) -> CmdResult {
    let ed = cx.editor();
    let frame = ed.focused_frame().ok_or(ops::WindowError::NoWindow)?;
    let view = ops::selected(ed, frame).ok_or(ops::WindowError::NoWindow)?;
    let loc = ops::locate(ed, view).ok_or(ops::WindowError::NoWindow)?;
    let panel = Some(ed.views[view].buffer) == list_id(ed)
        && (loc.place == ops::Place::Side || side::side_of(ed, view).is_some());
    if !panel {
        return crate::live::visit(cx, frame, b);
    }
    let main = side::main_window(ed, view).ok_or(ops::WindowError::NoWindow)?;
    // Visiting a stored window detaches this layout, including its popup.
    ed.flush(ed.views[main].buffer);
    let before = WindowConfig::of_tab(ed, &ed.frames[frame].tabs[loc.tab]);
    ops::select(ed, main)?;
    ops::quit(ed, view)?;
    crate::live::visit(cx, frame, b).inspect_err(|_| {
        config::restore(cx.editor(), frame, loc.tab, &before);
    })
}

#[derive(Hash)]
pub(crate) struct RowTarget {
    pub session: SessionId,
    pub request: u64,
    task: Range<usize>,
}

fn row_target(item: &Item) -> Option<&RowTarget> {
    let Some(Target::Custom(target)) = &item.target else {
        return None;
    };
    target.downcast_ref()
}

fn item_at(ed: &Editor, view: ViewId, buffer: BufferId) -> Option<ItemKey> {
    if list_id(ed)? != buffer {
        return None;
    }
    let head = ed.views.get(view)?.sels.primary().head;
    ed.buffers.get(buffer)?.items.at(head)
}

pub(crate) fn target_at(ed: &Editor, view: ViewId, buffer: BufferId) -> Option<&RowTarget> {
    let key = item_at(ed, view, buffer)?;
    row_target(ed.buffers.get(buffer)?.items.get(key)?)
}

type RowPosition = (Subject, usize);

/// A refresh restores each end of a selection by row and byte offset.
#[derive(PartialEq, Eq)]
pub(crate) struct ListSelection {
    ends: Vec<(RowPosition, Option<RowPosition>)>,
    primary: usize,
    region: ned_text::RegionState,
    rect: bool,
}

pub(crate) fn selection(ed: &Editor, buffer: BufferId, sels: &SelectionSet) -> Option<ListSelection> {
    if list_id(ed)? != buffer {
        return None;
    }
    let items = &ed.buffers.get(buffer)?.items;
    let position = |pos| {
        let key = items.at(pos)?;
        let item = items.get(key)?;
        let subject = match item.target {
            Some(Target::Buffer(b)) => Subject::Saved(b),
            _ => Subject::Session(row_target(item)?.session),
        };
        Some((subject, pos - items.range(key)?.start))
    };
    let mut ends = Vec::with_capacity(sels.len());
    for sel in sels.as_slice() {
        let mark = match sel.mark {
            Some(pos) => Some(position(pos)?),
            None => None,
        };
        ends.push((position(sel.head)?, mark));
    }
    Some(ListSelection {
        ends,
        primary: sels.primary_index(),
        region: sels.region,
        rect: sels.rect,
    })
}

/// The whole task on the current request's row, before clipping it to this window.
pub(crate) fn task_range(ed: &Editor, view: ViewId, id: SessionId, task: &str) -> Option<Range<usize>> {
    let buffer = ed.views.get(view)?.buffer;
    let key = item_at(ed, view, buffer)?;
    let b = ed.buffers.get(buffer)?;
    let row = row_target(b.items.get(key)?)?;
    let start = b.items.range(key)?.start;
    let at = start + row.task.start..start + row.task.end;
    (row.session == id
        && row.request == hub::session_ref(ed, id)?.request
        && b.text().get_slice(at.clone())?.to_cow() == task)
        .then_some(at)
}

pub(crate) fn saved_at(ed: &Editor, view: ViewId, buffer: BufferId) -> Option<BufferId> {
    let key = item_at(ed, view, buffer)?;
    match ed.buffers.get(buffer)?.items.get(key)?.target {
        Some(Target::Buffer(b)) => Some(b),
        _ => None,
    }
}

pub fn show(cx: &mut Cx<'_>, id: SessionId, how: Visit) -> CmdResult {
    let ed = cx.editor();
    let session = hub::session_ref(ed, id).ok_or_else(hub::gone)?;
    let Some(b) = session.attention_buffer(ed) else {
        let label = hub::name_of(ed, id).unwrap_or_default();
        return Err(CmdError::user(format!("{label} runs outside ned")));
    };
    if how == Visit::Here {
        return show_here(cx, b);
    }
    list::target::show(cx, b, how)?;
    if how != Visit::Preview {
        hub::mark_seen(cx, id);
    }
    Ok(())
}

pub(crate) fn changed(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(buf) = list_id(ed) else {
        return;
    };
    let state = ed.ext.get_or_default::<Rendering>();
    if state.running {
        state.again = true;
        return;
    }
    state.running = true;
    cx.spawn(TaskScope::Detached, "agents.list", move |core| {
        Box::pin(async move { renders(core, buf).await })
    });
}

async fn renders(core: AsyncCx, buf: BufferId) {
    loop {
        if let Err(err) = render(&core, buf).await
            && !matches!(err, CmdError::Cancelled)
        {
            tracing::debug!(target: "ned_agents", "agents list: {err}");
        }
        let again = core.update(|cx| {
            let state = cx.editor().ext.get_or_default::<Rendering>();
            if state.list != Some(buf) {
                return false;
            }
            let again = std::mem::take(&mut state.again);
            state.running = again;
            again
        });
        if again != Ok(true) {
            return;
        }
    }
}

/// Gives background renders a generation even before the first provider refresh.
/// Changing it invalidates any frozen rows still being laid out.
fn advance_generation(ed: &mut Editor, buf: BufferId) {
    if let Some((generation, _)) = list::provider::begin(ed, buf) {
        list::provider::end(ed, buf, generation);
    }
}

async fn render(core: &AsyncCx, buf: BufferId) -> Result<usize, CmdError> {
    let now = core.services().clock.now();
    let (Some(generation), (blocks, rows, next_age), width) = core.read(|r| {
        let ed = r.editor();
        (
            list::provider::current(ed, buf),
            blocks(ed, buf, now),
            width(ed, buf),
        )
    })?
    else {
        return Err(CmdError::Cancelled);
    };
    render_keyed(core, buf, blocks).await?;
    core.update(|cx| {
        if list::provider::is_current(cx.editor(), buf, generation) {
            rendered(cx, buf, width, next_age);
        }
    })?;
    Ok(rows)
}

fn rendered(cx: &mut Cx<'_>, buf: BufferId, width: usize, next_age: Option<Instant>) {
    if let Some(b) = cx.editor().buffers.get_mut(buf) {
        let shown = b.ext.get_or_default::<Shown>();
        shown.width = width;
        shown.next_age = next_age;
        tick::arm(cx, buf, next_age);
    }
}

const OPENING_RENDERS: usize = 3;

/// Retry a superseded render so popup height and point match the rows actually shown.
async fn render_shown(core: &AsyncCx, buf: BufferId) -> Result<usize, CmdError> {
    let mut last = Err(CmdError::Cancelled);
    for _ in 0..OPENING_RENDERS {
        let generation = core.read(|r| list::provider::current(r.editor(), buf))?;
        last = render(core, buf).await;
        let superseded = matches!(last, Err(CmdError::Cancelled))
            && core.read(|r| list::provider::current(r.editor(), buf))? != generation;
        if !superseded {
            break;
        }
    }
    last
}

fn width(ed: &Editor, buf: BufferId) -> usize {
    ed.views
        .iter()
        .filter(|(_, v)| v.buffer == buf)
        .filter_map(|(_, v)| usize::try_from(v.visible?.text_cols).ok())
        .max()
        .or_else(|| Some(shown(ed, buf).width).filter(|&w| w > 0))
        .unwrap_or(DEFAULT_WIDTH)
}

fn shown(ed: &Editor, buf: BufferId) -> Shown {
    ed.buffers
        .get(buf)
        .and_then(|b| b.ext.get::<Shown>().copied())
        .unwrap_or_default()
}

fn blocks(ed: &Editor, buf: BufferId, now: Instant) -> (Vec<KeyedBlock>, usize, Option<Instant>) {
    let (Some(state_faces), Some((chips, table_faces))) = (notify::faces(ed), crate::list::faces(ed)) else {
        return (Vec::new(), 0, None);
    };
    let current = shown(ed, buf).current;
    let mut rows: Vec<Row> = by_attention(ed)
        .into_iter()
        .map(|s| row_of(ed, s, now, current))
        .collect();
    let local = rows.partition_point(|r| !r.outside);
    rows.splice(
        local..local,
        ed.buffers.iter().filter_map(|(id, b)| {
            let saved = Saved::of(ed, b).filter(|s| s.agent)?;
            let place = ned_core::buffer::state::place(ed, id, &saved.project(ed), false);
            Some(Row {
                subject: Subject::Saved(id),
                state: AgentState::Idle,
                indicator: AgentState::Idle,
                outside: false,
                kind: (!saved.kind.is_empty() && !notify::shows_kind(b.name(), saved.kind))
                    .then(|| saved.kind.into()),
                name: b.name().clone(),
                project: (!place.is_empty()).then(|| place.into()),
                task: None,
                age: None,
                current: false,
            })
        }),
    );
    if rows.is_empty() {
        let mut empty = KeyedBlock::new("empty", "  No agent session.");
        empty.runs = vec![(0..empty.text.len(), face(state_faces.header))];
        empty.item = Some(Item::new(ItemKind::Entry).with_flags(list::ItemFlags::SKIP));
        return (vec![empty], 1, None);
    }
    let next_age = rows
        .iter()
        .filter_map(|r| r.age)
        .map(|age| now + row::age_changes_in(age))
        .min();
    let icons = opt(ed, TABLE_ICONS, buf, ViewId::default());
    let grouped = table::grouped(ed, buf);
    let face_of = |paint: Paint| match paint {
        Paint::Icon(AgentState::Working, true) => state_faces.outside_spinner,
        Paint::Icon(AgentState::Working, false) => state_faces.spinner,
        Paint::Icon(_, true) => state_faces.of(AgentState::Unknown),
        Paint::Icon(state, false) => state_faces.of(state),
        Paint::Chip(state) => chips.of(state),
        Paint::Name => state_faces.name,
        Paint::Current => table_faces.current,
        Paint::Dir => table_faces.detail,
        Paint::Age => table_faces.column,
    };
    let lines = row::lines(&rows, width(ed, buf), icons, grouped);
    let headers: usize = lines
        .iter()
        .filter_map(|l| l.table.group.as_ref())
        .map(|g| 1 + usize::from(g.after_another))
        .sum();
    let rows = lines.len() + headers;
    (
        lines.into_iter().map(|line| block(ed, line, &face_of)).collect(),
        rows,
        next_age,
    )
}

fn row_of(ed: &Editor, session: &AgentSession, now: Instant, current: Option<SessionId>) -> Row {
    let name = session.name(ed);
    let project = session
        .project
        .as_deref()
        .map(|dir| ned_core::project::root::display_name(ed, dir));
    let place = session.surface.buffer().map_or_else(String::new, |b| {
        ned_core::buffer::state::place(ed, b, project.as_deref().unwrap_or_default(), false)
    });
    Row {
        subject: Subject::Session(session.id),
        state: session.state,
        indicator: session.indicator(),
        outside: session.surface == Surface::External,
        kind: (!notify::shows_kind(&name, &session.kind)).then(|| session.kind.clone()),
        name: name.into(),
        project: (!place.is_empty()).then(|| place.into()),
        task: session
            .stop_reason()
            .map(Arc::from)
            .or_else(|| crate::list::task(ed, session))
            .or_else(|| (session.surface == Surface::External).then(|| Arc::from("outside ned"))),
        age: Some(now.saturating_duration_since(session.since)),
        current: current == Some(session.id),
    }
}

fn block(ed: &Editor, line: Line, face_of: &dyn Fn(Paint) -> ned_base::FaceId) -> KeyedBlock {
    let mut stamp = FxHasher::default();
    line.table.hash(&mut stamp);
    // The section follows a restored buffer across attention groups. Its
    // action target still changes on every new session or request.
    let buffer_key = |b: BufferId| {
        let original = ed.buffers.get(b)?.ext.get::<restore::RestoredProcess>()?;
        Some(format!("buffer-{}", original.0.to_wire()))
    };
    let (key, target) = match line.subject {
        Subject::Session(session) => {
            let s = hub::session_ref(ed, session);
            let row = RowTarget {
                task: line.task,
                session,
                request: s.map_or(0, |s| s.request),
            };
            row.hash(&mut stamp);
            let key = s
                .and_then(|s| s.surface.buffer())
                .and_then(buffer_key)
                .unwrap_or_else(|| session.to_wire().to_string());
            (key, Target::Custom(Arc::new(row)))
        }
        Subject::Saved(b) => {
            let key = buffer_key(b).unwrap_or_else(|| format!("buffer-{}", b.to_wire()));
            (key, Target::Buffer(b))
        }
    };
    let mut block = KeyedBlock::new(&key, &line.text);
    block.runs = line
        .paints
        .iter()
        .map(|(range, paint)| (range.start..range.end, face(face_of(*paint))))
        .collect();
    block.item = Some(
        Item::new(ItemKind::Entry)
            .with_target(target)
            .with_payload(Arc::new(line.table)),
    );
    block.stamp = Some(stamp.finish());
    block
}

pub(crate) fn by_attention(ed: &Editor) -> Vec<&AgentSession> {
    let mut sessions: Vec<&AgentSession> = hub::each(ed).collect();
    sessions.sort_by(|a, b| arbiter::attention_order(a, b));
    sessions
}

fn face(f: ned_base::FaceId) -> SpanProps {
    SpanProps {
        face: Some(f),
        ..SpanProps::default()
    }
}

fn on_visible(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let view = args.iter().find_map(|a| match a {
        Value::Handle(Handle::View(v)) => Some(*v),
        _ => None,
    });
    let ed = cx.editor();
    let Some(buf) = view.and_then(|v| ed.views.get(v)).map(|v| v.buffer) else {
        return Ok(Value::Nil);
    };
    let last = shown(ed, buf);
    if width(ed, buf) != last.width {
        changed(cx);
    } else {
        tick::arm(cx, buf, last.next_age);
    }
    Ok(Value::Nil)
}

fn agents_buffer(cx: &mut Cx<'_>) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    if let Some(b) = list_id(ed) {
        return Ok(b);
    }
    let b = ed.create_singleton(BufferSpec {
        history: HistoryPolicy::None,
        ..BufferSpec::new(AGENTS_BUFFER, BufferKind::Special).tool(AGENTS_KIND)
    });
    ed.ext.insert(Rendering {
        list: Some(b),
        ..Rendering::default()
    });
    advance_generation(ed, b);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(Shown::default());
        buffer.provider = Some(Rc::new(AgentsProvider));
        buffer
            .ext
            .insert(ned_core::buffer::name::RenameRow(|ed, view, b| {
                if let Some(saved) = saved_at(ed, view, b) {
                    return Ok(saved);
                }
                let row = target_at(ed, view, b).ok_or_else(|| CmdError::user("Choose an agent first"))?;
                crate::api::rename_target(ed, row.session)
            }));
    }
    table::show(ed, b);
    let mode = ned_core::mode::named(ed, AGENTS_MODE)
        .ok_or_else(|| CmdError::user("The agent-list mode is not defined"))?;
    activate::set_major(cx, b, mode)?;
    Ok(b)
}

pub(crate) async fn list_command(core: AsyncCx, inv: Invocation, session: Option<SessionId>) -> CmdResult {
    let buf = core.update(|cx| {
        cx.editor().flush(inv.buffer);
        let current = context::current(cx.editor(), inv.view, inv.buffer);
        let b = agents_buffer(cx)?;
        if let Some(buffer) = cx.editor().buffers.get_mut(b) {
            buffer.ext.get_or_default::<Shown>().current = current;
        }
        Ok::<_, CmdError>(b)
    })??;
    // The popup fits the rows the headers take too, which the buffer's lines do not count.
    let rows = render_shown(&core, buf).await?;
    core.update(|cx| {
        let most = opt(cx.editor(), POPUP_MAX_ROWS, buf, ViewId::default());
        let rows = u16::try_from(rows.min(most)).unwrap_or(u16::MAX);
        let params = DisplayParams {
            height: Fit::MaxRows(rows),
            ..DisplayParams::POPUP
        };
        let ed = cx.editor();
        ed.flush(buf);
        let row = ed.buffers.get(buf).and_then(|b| {
            let key = b.items.first(|_, item| match session {
                Some(id) => row_target(item).is_some_and(|row| row.session == id),
                None => item.payload.is_some(),
            })?;
            b.items.range(key)
        });
        let view = if session.is_some() {
            if row.is_none() {
                return Err(hub::gone());
            }
            crate::live::visit_popup(cx, inv.frame, buf, params)?
        } else {
            display_buffer(cx, buf, DisplayAction::BottomPopup, params)
                .ok_or_else(|| CmdError::user("No window to show the agents in"))?
        };
        let ed = cx.editor();
        if let (Some(range), Some(v)) = (row, ed.views.get_mut(view)) {
            v.sels = SelectionSet::new(range.start);
        }
        let next_age = shown(ed, buf).next_age;
        tick::arm(cx, buf, next_age);
        Ok(())
    })?
}

fn copy_resume(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let id = hub::current(ed, inv.view, inv.buffer).ok_or_else(|| CmdError::user("No agent session here"))?;
    let session = hub::session(ed, id).ok_or_else(hub::gone)?;
    let label = session.name(ed);
    if let Surface::Acp(b) = session.surface
        && crate::acp::sessions::native(ed, b).is_some()
    {
        return Err(CmdError::user(
            "Reconnect this conversation in its buffer with \\[agents.acp_retry]",
        ));
    }
    let mut spec = session
        .resume
        .ok_or_else(|| CmdError::user(format!("{label} cannot be resumed yet")))?;
    spec.argv = hub::with_executable(ed, &session.kind, spec.argv);
    let shell = ned_term::env::shell(cx, inv.buffer).0;
    let line = crate::resume::command_line(&spec, ned_core::shell::ShellKind::of(&shell));
    kill_new(cx, KillEntry::text(line.as_str()));
    cx.editor().message_literal(format!("Copied: {line}"));
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::session::restore::register_singleton(reg, AGENTS_KIND);
    let list_mode = ned_core::mode::named(reg.editor(), "list")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the list mode is not defined")))?;
    let owner = reg.unit();
    let mode: ModeId = reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(AGENTS_MODE),
        kind: ModeKind::Major,
        parent: Some(list_mode),
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Agents")),
        keymap: ned_base::KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from("The agent sessions, grouped by attention (`agents.list`)."),
    })?;
    list::define_behavior(reg, mode, Rc::new(AgentsBehavior));
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::BufferRenamed,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        owner,
        callback: Callback::Rust(Rc::new(|cx: &mut Cx<'_>, _: &[Value]| {
            if let Some(buf) = list_id(cx.editor()) {
                let now = cx.services().clock.now();
                advance_generation(cx.editor(), buf);
                let width = width(cx.editor(), buf);
                let (rows, _, next_age) = blocks(cx.editor(), buf, now);
                let result =
                    ned_core::section::render_inline(cx, buf, ned_core::section::keyed::keyed_doc(&rows));
                if result.is_err() {
                    changed(cx);
                } else {
                    rendered(cx, buf, width, next_age);
                }
            }
            Ok(Value::Nil)
        })),
    });
    subscribe_with(
        reg,
        Subscription {
            id: SubId::default(),
            kind: EventKind::ViewVisibleRange,
            priority: 0,
            scope: Scope::Mode(mode),
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(on_visible)),
            owner,
        },
        SubOptions::default(),
    );
    reg.command(CommandDef::anywhere(
        "agents.list",
        "Show the agent sessions grouped by state.",
        Handler::Async(|core, inv, _args| Box::pin(list_command(core, inv, None))),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["agent-list"]),
        "agents.copy_resume",
        "In the agents list, copy the command to resume the terminal agent at point.",
        Handler::Sync(copy_resume),
    ))?;
    Ok(())
}
