// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The instance-wide list shared by Live's panel and picker.

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, FrameId, JobId, SessionId, ViewId, WireId};
use ned_complete::session::{self, Choice, EmptyInput, PickerDef, SessionSpec, SortOrder};
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};
use ned_core::buffer::state::{BufferState, buffer_state};
use ned_core::buffer::{Buffer, BufferKind, kind};
use ned_core::command::args::{ArgValue, Args};
use ned_core::command::{CommandDef, Handler, Invocation};
use ned_core::list::Target;
use ned_core::option::{OptType, opt};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::{recipe::text_field, restore};
use ned_core::value::Handle;
use ned_core::{AsyncCx, Callback, CmdError, CmdResult, Cx, Editor, Value, space};
use ned_term::manager;

use crate::acp::session::Phase;
use crate::session::{AgentState, Surface, WaitFor};
use crate::{hub, live, live_panel, notify};

ned_core::option_enum! {
    /// How Live groups its entries.
    pub enum GroupBy { Type = "type", Space = "space" }
}

fn kinds() -> Vec<Arc<str>> {
    ["agents", "terminals"].map(Arc::from).to_vec()
}

ned_core::declare_options! {
    /// Kinds of entries shown in Live.
    pub GROUPS: Vec<Arc<str>> = "live.groups", default kinds(), scopes GLOBAL, flags PERSIST,
        type OptType::List(Box::new(OptType::Enum(kinds().into()))), example vec![Arc::from("agents")], apply refresh;
    /// Group Live entries by type or by space.
    pub GROUP_BY: GroupBy = "live.group_by", default GroupBy::Type, scopes GLOBAL, flags PERSIST,
        example GroupBy::Space, apply refresh;
    /// Keep headings for enabled groups with no entries in Live.
    pub SHOW_EMPTY: bool = "live.show_empty_groups", default false, scopes GLOBAL, flags PERSIST,
        example true, apply refresh;
    /// Preview the highlighted entry as you move through the Live panel.
    pub FOLLOW: bool = "live.follow", default false, scopes GLOBAL, flags PERSIST, example true;
    /// Label the first nine Live entries with the digits that select them
    /// in `ned-adv360`. Each digit passes its number to
    /// `live.select_index` even when the labels are hidden.
    pub SHOW_NUMBERS: bool = "live.show_numbers", default false, scopes GLOBAL, flags PERSIST,
        example true, apply numbers_changed;
}

/// A restored conversation can stay disconnected after its first visit.
pub(crate) struct Saved<'a> {
    pub agent: bool,
    pub kind: &'a str,
    pub dir: &'a Path,
    project: &'a Path,
}

impl<'a> Saved<'a> {
    pub fn of(ed: &Editor, b: &'a Buffer) -> Option<Self> {
        if b.kind != BufferKind::Special {
            return None;
        }
        if let Some((recipe, data)) = restore::placeholder_process(b) {
            let agent = recipe == kind::AGENT || b.props.kind.as_ref() == kind::AGENT;
            let kind = if agent {
                text_field(data, "acp")
                    .or_else(|| text_field(data, "agent"))
                    .or_else(|| data["argv"][0].as_str())
            } else {
                text_field(data, "name")
            };
            let dir = text_field(data, "cwd").map_or(b.dir.as_path(), Path::new);
            return Some(Self {
                agent,
                kind: kind.filter(|k| !k.contains(char::is_control)).unwrap_or_default(),
                dir,
                project: text_field(data, "project").map_or(dir, Path::new),
            });
        }
        b.ext.get::<restore::RestoredProcess>()?;
        let thread = b.ext.get::<crate::acp::buffer::Thread>()?;
        hub::session_in(ed, b.id).is_none().then_some(Self {
            agent: true,
            kind: &thread.kind,
            dir: &thread.cwd,
            project: thread.project.as_deref().unwrap_or(&thread.cwd),
        })
    }

    pub fn project(&self, ed: &Editor) -> Arc<str> {
        ned_core::project::root::display_name(ed, self.project)
    }

    fn state(&self, ed: &Editor, name: &str) -> Option<BufferState> {
        let face = notify::faces(ed)?.idle;
        let idle = AgentState::Idle.name();
        Some(BufferState {
            project: Some(self.project(ed)),
            task: None,
            face,
            icon: Some((crate::list::row::IDLE, face)),
            label: if self.kind.is_empty() || notify::shows_kind(name, self.kind) {
                idle.to_owned()
            } else {
                format!("{} {idle}", self.kind)
            },
            rank: 0,
            clock: None,
        })
    }
}

pub(crate) fn reject_saved(ed: &Editor, buffer: BufferId) -> CmdResult {
    match ed.buffers.get(buffer).and_then(|b| Saved::of(ed, b)) {
        Some(saved) if saved.agent => Err(hub::not_connected()),
        Some(_) => Err(CmdError::user("Choose a running terminal row")),
        None => Ok(()),
    }
}

/// Replacing the process in a buffer invalidates actions taken on its earlier row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub buffer: BufferId,
    pub agent: Option<SessionId>,
    pub terminal: Option<JobId>,
}

impl Entry {
    /// Buffer order survives restoration and lists a shell-launched agent only once.
    pub fn all(ed: &Editor) -> impl Iterator<Item = Self> + '_ {
        ed.buffers
            .iter()
            .filter(|(_, b)| matches!(b.kind, BufferKind::Special | BufferKind::Terminal(_)))
            .filter_map(move |(id, _)| Self::of(ed, id))
    }

    pub fn of(ed: &Editor, buffer: BufferId) -> Option<Self> {
        // The managers forget a closed buffer when its queued BufferKilled event runs.
        let b = ed.buffers.get(buffer)?;
        let agent = hub::session_in(ed, buffer);
        let terminal = manager::terminal(ed, buffer).map(|t| t.job());
        (agent.is_some() || terminal.is_some() || Saved::of(ed, b).is_some()).then_some(Self {
            buffer,
            agent,
            terminal,
        })
    }

    pub fn saved(self) -> bool {
        self.agent.is_none() && self.terminal.is_none()
    }

    pub fn running(self, ed: &Editor) -> bool {
        !self.saved() && !self.exited(ed)
    }

    pub fn check(self, ed: &Editor) -> CmdResult {
        if Self::of(ed, self.buffer) == Some(self) {
            Ok(())
        } else {
            Err(CmdError::user("That Live entry has closed or restarted"))
        }
    }

    pub fn exited(self, ed: &Editor) -> bool {
        manager::terminal(ed, self.buffer).is_some_and(|t| t.exited())
            || self
                .agent
                .and_then(|id| hub::acp_ref(ed, id))
                .is_some_and(|link| link.phase == Phase::Ended)
    }

    pub fn key(self) -> String {
        format!(
            "{}-{}-{}",
            self.buffer.to_wire(),
            self.agent.map_or(0, |s| s.to_wire()),
            self.terminal.map_or(0, |t| t.to_wire())
        )
    }
}

pub(crate) struct Row {
    pub entry: Entry,
    pub name: Arc<str>,
    pub state: Option<BufferState>,
    pub brief: String,
    pub place: String,
    pub changes_in: Option<Duration>,
}

impl Row {
    /// An agent's empty task must still hide the launcher.
    pub fn activity(&self, ed: &Editor) -> String {
        let action = if self.entry.agent.is_some() {
            self.state.as_ref().and_then(|s| s.task.clone())
        } else if self.state.as_ref().is_some_and(|s| s.clock.is_some()) {
            manager::activity_label(ed, self.entry.buffer)
        } else {
            None
        };
        crate::list::row::one_line(action.as_deref().unwrap_or_default()).into_owned()
    }
}

fn terminal_brief(ed: &Editor, buffer: BufferId) -> String {
    if let Some(program) = manager::full_screen_program(ed, buffer) {
        return crate::notify::command_text(&program);
    }
    match manager::activity(ed, buffer) {
        None => "idle".to_owned(),
        Some(command) => match command.finished {
            Some((_, Some(code))) => format!("exit {code}"),
            Some((_, None)) => "finished".to_owned(),
            None => "running".to_owned(),
        },
    }
}

/// A space can change its name or share a title with a type heading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GroupKey {
    Agents,
    Terminals,
    Space(Option<space::SpaceId>),
}

pub(crate) struct Group {
    pub key: GroupKey,
    pub title: Arc<str>,
    pub rows: Vec<Row>,
}

impl Group {
    fn new(key: GroupKey, title: Arc<str>) -> Self {
        Self {
            key,
            title,
            rows: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    All,
    Agents,
    Shells,
}

const PICKER_SCOPES: [Scope; 3] = [Scope::All, Scope::Agents, Scope::Shells];

impl Scope {
    fn picker(self) -> &'static str {
        match self {
            Self::All => "live",
            Self::Agents => "live-agents",
            Self::Shells => "live-shells",
        }
    }
}

pub(crate) fn groups(ed: &Editor, now: Instant, scope: Scope, query: &str) -> (Vec<Group>, Option<Duration>) {
    let mut filtered_age: Option<Duration> = None;
    let (b, v) = (BufferId::default(), ViewId::default());
    let enabled_groups = opt(ed, GROUPS, b, v);
    let enabled = |agent| match scope {
        Scope::All => enabled_groups
            .iter()
            .any(|k| k.as_ref() == if agent { "agents" } else { "terminals" }),
        Scope::Agents => agent,
        Scope::Shells => !agent,
    };
    let by_space = opt(ed, GROUP_BY, b, v) == GroupBy::Space;
    let spaces: Vec<_> = space::ids(ed)
        .into_iter()
        .filter_map(|id| Some((id, space::name(ed, id)?)))
        .collect();
    let mut groups: Vec<Group> = if by_space {
        spaces
            .iter()
            .map(|(id, name)| Group::new(GroupKey::Space(Some(*id)), name.clone()))
            .collect()
    } else {
        [(GroupKey::Agents, "Agents"), (GroupKey::Terminals, "Terminals")]
            .into_iter()
            .filter(|(key, _)| enabled(*key == GroupKey::Agents))
            .map(|(key, name)| Group::new(key, Arc::from(name)))
            .collect()
    };
    let query = query.to_lowercase();
    for entry in Entry::all(ed) {
        let id = entry.buffer;
        let Some(buffer) = ed.buffers.get(id) else {
            continue;
        };
        let session = hub::for_buffer(ed, id);
        let saved = Saved::of(ed, buffer);
        let agent = session.is_some() || saved.as_ref().is_some_and(|s| s.agent);
        if !enabled(agent) || (scope == Scope::Shells && !entry.running(ed)) {
            continue;
        }
        let origin = space::origin(ed, id)
            .and_then(|id| spaces.iter().find(|(s, _)| *s == id))
            .or_else(|| spaces.iter().find(|(s, _)| space::holds(ed, *s, id)));
        let space = origin.map_or("Unassigned", |(_, name)| name.as_ref());
        let (kind_key, kind) = if agent {
            (GroupKey::Agents, "Agents")
        } else {
            (GroupKey::Terminals, "Terminals")
        };
        let (key, group) = if by_space {
            (GroupKey::Space(origin.map(|(id, _)| *id)), space)
        } else {
            (kind_key, kind)
        };
        let mut state = buffer_state(ed, id).or_else(|| saved.as_ref()?.state(ed, buffer.name()));
        let place = state
            .as_ref()
            .map_or_else(String::new, |s| s.detail(ed, id, by_space));
        let brief = match session {
            Some(s) => match s.state {
                AgentState::Blocked => "waiting".to_owned(),
                AgentState::Working if matches!(s.surface, Surface::Acp(_)) => {
                    s.reason.as_deref().unwrap_or("working").to_owned()
                }
                AgentState::Done => format!(
                    "{} {}",
                    s.stop_reason().unwrap_or("done"),
                    crate::list::row::age_text(now.saturating_duration_since(s.since))
                ),
                other => other.name().to_owned(),
            },
            None => terminal_brief(ed, id),
        };
        if let (Some(s), Some(status)) = (session, state.as_mut()) {
            match s.state {
                AgentState::Blocked if s.wait_for == Some(WaitFor::Input) => {
                    status.icon = Some((ned_display::Icon::new("agent-input", "?", "?"), status.face));
                }
                AgentState::Done => {
                    let age = crate::list::row::age_text(now.saturating_duration_since(s.since));
                    status.label.push_str(&format!(" {age} ago"));
                }
                _ => {}
            }
        }
        let changes_in = match session.map(|s| (s.state, s.since)) {
            Some((AgentState::Done, since)) => Some(crate::list::row::age_changes_in(
                now.saturating_duration_since(since),
            )),
            _ => state
                .as_ref()
                .is_some_and(|s| s.clock.is_some())
                .then(|| Duration::from_secs(1)),
        };
        if !query.is_empty() {
            let memberships: Vec<_> = spaces
                .iter()
                .filter(|(s, _)| space::holds(ed, *s, id))
                .map(|(_, name)| name.as_ref())
                .collect();
            let search = format!(
                "{} {kind} {} {} {} {place} {} {}",
                buffer.name(),
                session.map_or("", |s| &s.kind),
                state.as_ref().map_or("", |s| &s.label),
                memberships.join(" "),
                saved.as_ref().map_or(buffer.dir.as_path(), |s| s.dir).display(),
                if entry.exited(ed) { "finished exited" } else { "" }
            )
            .to_lowercase();
            if !query.split_whitespace().all(|word| search.contains(word)) {
                // Elapsed time is searchable even while a finished agent has no matching row.
                if session.is_some_and(|s| s.state == AgentState::Done)
                    && let Some(after) = changes_in
                {
                    filtered_age = Some(filtered_age.map_or(after, |old| old.min(after)));
                }
                continue;
            }
        }
        let index = groups.iter().position(|g| g.key == key).unwrap_or_else(|| {
            groups.push(Group::new(key, Arc::from(group)));
            groups.len() - 1
        });
        groups[index].rows.push(Row {
            entry,
            name: buffer.name().clone(),
            state,
            brief,
            place,
            changes_in,
        });
    }
    if opt(ed, SHOW_EMPTY, b, v) {
        groups.sort_by_key(|g| g.rows.is_empty());
    } else {
        groups.retain(|g| !g.rows.is_empty());
    }
    (groups, filtered_age)
}

struct LiveSource {
    origin: BufferId,
    scope: Scope,
    notes: std::cell::RefCell<Vec<Arc<str>>>,
}

impl Source for LiveSource {
    fn name(&self) -> &str {
        self.scope.picker()
    }
    fn category(&self) -> Category {
        Category::Buffer
    }
    fn literal_query(&self) -> bool {
        true
    }
    fn titles_sections(&self) -> bool {
        true
    }
    fn debounce(&self) -> Duration {
        Duration::ZERO
    }
    fn footer(&self, _: &Editor, _: Option<&Candidate>) -> Vec<Arc<str>> {
        self.notes.borrow().clone()
    }
    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> CmdResult {
        let mut candidates = Vec::new();
        let mut notes = self.notes.borrow_mut();
        notes.clear();
        let now = cx.services().clock.now();
        let ed = cx.editor();
        let (mut groups, filtered_age) = groups(ed, now, self.scope, &req.input);
        if self.scope != Scope::Shells {
            let priority = |row: &Row| {
                let id = row.entry.buffer;
                (
                    // In Live a directory match can include every terminal in the project.
                    self.scope != Scope::All || row.name != req.input,
                    id == self.origin,
                    std::cmp::Reverse(ed.buffers.get(id).map_or(0, |b| b.last_visited)),
                )
            };
            for group in &mut groups {
                group.rows.sort_by_key(priority);
            }
            groups.sort_by_key(|g| {
                g.rows
                    .first()
                    .map(priority)
                    .unwrap_or((true, true, std::cmp::Reverse(0)))
            });
        }
        if let Some(after) = filtered_age {
            tick(cx, after);
        }
        for group in groups {
            let heading = Arc::<str>::from(format!("{}  {}", group.title, group.rows.len()));
            if group.rows.is_empty() {
                notes.push(heading.clone());
            }
            for row in group.rows {
                let mut c = Candidate::new(row.name)
                    .with_key(row.entry.key())
                    .with_target(Target::Buffer(row.entry.buffer))
                    .with_group(heading.clone())
                    .with_annotation(row.place);
                c.menu = Some("live.actions");
                if let Some(after) = row.changes_in {
                    tick(cx, after);
                }
                if let Some(state) = row.state {
                    (c.icon, c.icon_face) = state.icon.unzip();
                    c.marks.push((state.label.into(), state.face));
                }
                candidates.push(c);
            }
        }
        if candidates.is_empty() {
            notes.push(if req.input.is_empty() {
                "No live terminals or agents".into()
            } else {
                format!("No matches for {}", req.input).into()
            });
        }
        drop(notes);
        ned_complete::source::deliver(cx, sink, CandidateBatch(candidates));
        Ok(())
    }
}

struct Timer(Instant, ned_base::TimerId);

/// The panel closed or lost its last clock. A Live picker may still need the timer.
pub(crate) fn stop_panel_clock(ed: &mut Editor) {
    if ed.ext.get::<Timer>().is_none() {
        return;
    }
    let picker = ed
        .frames
        .iter()
        .any(|(id, _)| crate::live_actions::picker(ed, id).is_some());
    if !picker && let Some(timer) = ed.ext.remove::<Timer>() {
        ed.timers.cancel(timer.1);
    }
}

pub(crate) fn tick(cx: &mut Cx<'_>, after: Duration) {
    let due = cx.services().clock.now() + after;
    if cx.editor().ext.get::<Timer>().is_some_and(|t| t.0 <= due) {
        return;
    }
    let ed = cx.editor();
    if let Some(previous) = ed.ext.remove::<Timer>() {
        ed.timers.cancel(previous.1);
    }
    let timer = ed.timers.add_redraw(
        due,
        Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
            cx.editor().ext.remove::<Timer>();
            refresh(cx, &[])
        })),
    );
    ed.ext.insert(Timer(due, timer));
}

fn numbers_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    live_panel::look_changed(cx.editor());
    refresh(cx, args)
}

pub(crate) fn refresh(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    for scope in PICKER_SCOPES {
        session::rebuild(cx, scope.picker());
    }
    crate::send_target::refresh(cx);
    live_panel::changed(cx, args)
}

pub(crate) async fn pick(core: &AsyncCx, inv: &Invocation, name: &str) -> Result<Entry, CmdError> {
    core.update(|cx| cx.editor().flush(inv.buffer))?;
    match session::pick_named(core, Asker::of(inv), name).await? {
        Choice::Candidate(row) => core
            .read(|r| crate::live_actions::entry_of(r.editor(), row))?
            .ok_or_else(|| CmdError::user("That Live entry has closed or restarted")),
        _ => Err(CmdError::user("No matching Live entry")),
    }
}

pub(crate) fn picker_space(ed: &Editor, frame: FrameId, buffer: BufferId) -> Option<space::SpaceId> {
    space::filter(ed, frame)?
        .contains(&buffer)
        .then(|| space::space_of(ed, frame))
}

async fn switch(core: AsyncCx, inv: Invocation, name: &str) -> CmdResult {
    let target = pick(&core, &inv, name).await?;
    core.update(|cx| {
        let within = picker_space(cx.editor(), inv.frame, target.buffer);
        live::visit_in(cx, inv.frame, target.buffer, within)
    })?
}

async fn switch_agent(core: AsyncCx, inv: Invocation, args: Args) -> CmdResult {
    let Some(ArgValue::Value(Value::Handle(Handle::Session(id)))) = args.get(0) else {
        return switch(core, inv, "live-agents").await;
    };
    let buffer = core
        .read(|r| hub::surface_of(r.editor(), *id).map(|s| s.buffer()))?
        .ok_or_else(hub::gone)?;
    match buffer {
        Some(buffer) => core.update(|cx| live::visit(cx, inv.frame, buffer))?,
        None => crate::list_buffer::list_command(core, inv, Some(*id)).await,
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    for scope in PICKER_SCOPES {
        session::define_picker(
            reg,
            PickerDef {
                name: Arc::from(scope.picker()),
                build: Rc::new(move |_, ctx| {
                    Ok(SessionSpec {
                        sort: SortOrder::Store,
                        empty_input: if scope == Scope::Shells {
                            EmptyInput::Preselect
                        } else {
                            EmptyInput::First
                        },
                        require_match: true,
                        icons: true,
                        keymap: Some("picker:live".into()),
                        ..SessionSpec::new(
                            "Switch to: ",
                            Rc::new(LiveSource {
                                origin: ctx.buffer,
                                scope,
                                notes: Default::default(),
                            }),
                        )
                    })
                }),
            },
        )?;
    }
    reg.command(CommandDef::anywhere(
        "live.switch",
        "Find and visit a terminal or agent across tabs and spaces.\n\nOn empty input, \\<picker>\\[prompt.submit_input] visits the most recently used other live entry.",
        Handler::Async(|core, inv, _| Box::pin(switch(core, inv, "live"))),
    ))?;
    reg.command(CommandDef::anywhere(
        "agents.switch",
        "Find and visit an agent across tabs and spaces.\n\nOn empty input, \\<picker>\\[prompt.submit_input] visits the most recently used other agent.",
        Handler::Async(|core, inv, args| Box::pin(switch_agent(core, inv, args))),
    ))?;
    reg.command(CommandDef::anywhere(
        "terminal.switch",
        "Switch to a terminal or live agent. If it's already visible, focus its window.\n\n\
         With an empty query, `\\<picker>\\[prompt.submit_input]` returns to the most recently used \
         other entry, preferring the current space.",
        Handler::Async(|core, inv, _| Box::pin(switch(core, inv, "terminals"))),
    ))?;
    Ok(())
}
