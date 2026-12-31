// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Send destinations are remembered per source project. If the project has no unique match,
//! a single matching entry in the sending tab can still be suggested.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, SessionId, ViewId, WireId};
use ned_complete::session::{self, Choice, PickerDef, SessionSpec, SortOrder};
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};
use ned_core::command::{Args, CommandDef, Handler, Invocation};
use ned_core::list::Target;
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor};
use ned_term::manager::{self, TermInput};
use rustc_hash::FxHashMap;

use crate::git::Place;
use crate::live_rows::Entry;
use crate::session::{AgentState, StateSource, Surface};
use crate::{acp, hub, live, live_actions, live_panel};

#[derive(Default)]
struct Targets {
    revision: u64,
    agents: FxHashMap<PathBuf, AgentTarget>,
    shells: FxHashMap<PathBuf, Entry>,
    focused: Option<Entry>,
}

struct AgentTarget {
    id: SessionId,
    revision: u64,
}

/// The root can be discovered during startup. Order choices when made, then
/// compare them for the resolved project even if the starts finish out of order.
pub(crate) struct PendingTarget {
    pub(crate) source: BufferId,
    revision: u64,
}

impl PendingTarget {
    pub(crate) fn new(ed: &mut Editor, source: BufferId) -> Self {
        let targets = ed.ext.get_or_default::<Targets>();
        targets.revision += 1;
        Self {
            source,
            revision: targets.revision,
        }
    }

    pub(crate) fn remember(&self, ed: &mut Editor, id: SessionId) -> bool {
        if ed.buffers.get(self.source).is_none() {
            return false;
        }
        let root = project(ed, self.source);
        let targets = ed.ext.get_or_default::<Targets>();
        if let Some(current) = targets.agents.get(&root)
            && current.revision > self.revision
        {
            return current.id == id;
        }
        targets.agents.insert(
            root,
            AgentTarget {
                id,
                revision: self.revision,
            },
        );
        true
    }
}

fn project(ed: &Editor, source: BufferId) -> PathBuf {
    if let Some(root) = hub::for_buffer(ed, source).and_then(|s| s.project.as_ref()) {
        return root.clone();
    }
    let Some(dir) = ed.buffers.get(source).map(|b| &b.dir) else {
        return PathBuf::new();
    };
    if let Some(root) = ned_core::project::root::cached_root(ed, dir).flatten() {
        return root.dir;
    }
    // An agent can declare its project even when that tree has no project marker.
    hub::each(ed)
        .filter(|s| s.surface.buffer().is_some())
        .filter_map(|s| s.project.as_ref())
        .filter(|root| dir.starts_with(root))
        .max_by_key(|root| root.components().count())
        .cloned()
        .unwrap_or_else(|| dir.to_path_buf())
}

pub(crate) fn remember(ed: &mut Editor, source: BufferId, entry: Entry) {
    if let Some(id) = entry.agent {
        remember_agent(ed, source, id);
    } else {
        let root = project(ed, source);
        ed.ext.get_or_default::<Targets>().shells.insert(root, entry);
    }
}

pub(crate) fn remember_agent(ed: &mut Editor, source: BufferId, id: SessionId) {
    PendingTarget::new(ed, source).remember(ed, id);
}

pub(crate) fn focused(ed: &mut Editor, buffer: Option<BufferId>) {
    // A picker temporarily takes focus. Keep its explicit choice when the agent regains focus.
    if ed
        .focused_frame()
        .is_some_and(|frame| ed.focused_view(frame) != ned_core::view::ops::selected(ed, frame))
    {
        return;
    }
    let entry = buffer.and_then(|b| Entry::of(ed, b)).filter(|e| e.running(ed));
    if ed.ext.get::<Targets>().and_then(|t| t.focused) != entry {
        ed.ext.get_or_default::<Targets>().focused = entry;
        if let Some(entry) = entry {
            remember(ed, entry.buffer, entry);
        }
    }
}

fn one<T>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

fn suggested(ed: &Editor, source: BufferId, view: ViewId, agents: bool) -> Option<Entry> {
    let root = project(ed, source);
    let entries: Vec<_> = Entry::all(ed)
        .filter(|e| e.agent.is_some() == agents && e.running(ed))
        .collect();
    let own = one(entries.iter().copied().filter(|e| project(ed, e.buffer) == root));
    own.or_else(|| {
        let loc = ned_core::view::ops::locate(ed, view)?;
        let windows = ed.frames.get(loc.frame)?.tabs.get(loc.tab)?.windows();
        one(entries.into_iter().filter(|e| {
            windows
                .iter()
                .any(|v| ed.views.get(*v).is_some_and(|v| v.buffer == e.buffer))
        }))
    })
}

pub(crate) fn can_receive(ed: &Editor, id: SessionId) -> bool {
    let Some(s) = hub::session_ref(ed, id).filter(|s| s.source != Some(StateSource::Process)) else {
        return false;
    };
    if let Surface::Acp(b) = s.surface {
        return ed.buffers.get(b).is_some() && acp::session::recipient(ed, id).is_some();
    }
    s.surface
        .buffer()
        .is_some_and(|b| ed.buffers.get(b).is_some() && !manager::terminal(ed, b).is_some_and(|t| t.exited()))
        || crate::claude::ide_server::connected(ed, id)
}

#[derive(Clone, Copy)]
pub(crate) enum Recipient {
    Session(SessionId),
    NewHere,
}

pub(crate) async fn agent(
    core: &AsyncCx,
    inv: &Invocation,
    source: BufferId,
    choose: bool,
    allow_external: bool,
) -> Result<Recipient, CmdError> {
    let recipients = if allow_external {
        Agents::Recipients
    } else {
        Agents::Local
    };
    let current = live_actions::current_entry(core, inv).await?;
    let found = core.update(|cx| {
        let ed = cx.editor();
        if let Some((row, _)) = current {
            row.check(ed)?;
            if row.agent.is_some() && row.exited(ed) {
                return Err(CmdError::user("The selected agent has exited"));
            }
            return row
                .agent
                .filter(|id| recipients.includes(ed, *id))
                .map(|id| Some(Recipient::Session(id)))
                .ok_or_else(|| CmdError::user("Choose a running agent row"));
        }
        if choose {
            return Ok(None);
        }
        if let Some(id) = hub::target_at(ed, inv.view, inv.buffer)? {
            return recipients
                .includes(ed, id)
                .then_some(Some(Recipient::Session(id)))
                .ok_or_else(|| CmdError::user("The selected agent cannot receive context"));
        }
        if !hub::each(ed).any(|s| recipients.includes(ed, s.id)) {
            return Ok(Some(Recipient::NewHere));
        }
        let root = project(ed, source);
        Ok(ed
            .ext
            .get::<Targets>()
            .and_then(|targets| targets.agents.get(&root))
            .map(|target| target.id)
            .filter(|id| recipients.includes(ed, *id))
            .or_else(|| {
                suggested(ed, source, inv.view, true)?
                    .agent
                    .filter(|id| recipients.includes(ed, *id))
            })
            .map(Recipient::Session))
    })??;
    if let Some(target) = found {
        return Ok(target);
    }
    recipients.pick(core, inv, "Send to agent: ").await
}

/// Selection includes external sessions. Sends need a connection or a running buffer.
#[derive(Clone, Copy)]
enum Agents {
    All,
    Recipients,
    Local,
}

/// Commands that need an existing session must never offer to start one.
pub(crate) async fn pick_session(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &'static str,
) -> Result<SessionId, CmdError> {
    match Agents::All.pick(core, inv, prompt).await? {
        Recipient::Session(id) => Ok(id),
        Recipient::NewHere => Err(CmdError::Quit),
    }
}

impl Agents {
    fn spec(self) -> SessionSpec {
        SessionSpec {
            require_match: true,
            sort: SortOrder::Store,
            icons: true,
            ..SessionSpec::new("Agent: ", Rc::new(self))
        }
    }

    fn includes(self, ed: &Editor, id: SessionId) -> bool {
        match self {
            Self::All => true,
            Self::Recipients => can_receive(ed, id),
            Self::Local => {
                hub::surface_of(ed, id).is_some_and(|s| s.buffer().is_some()) && can_receive(ed, id)
            }
        }
    }

    fn resolve(self, ed: &Editor, row: &Candidate) -> Option<Recipient> {
        let chosen = match row.target.as_ref()? {
            Target::Buffer(b) => {
                let entry = Entry::of(ed, *b)?;
                if row.key.as_deref()? != entry.key() {
                    return None;
                }
                Recipient::Session(entry.agent?)
            }
            Target::Custom(target) => *target.downcast_ref::<Recipient>()?,
            _ => return None,
        };
        match chosen {
            Recipient::Session(id) if hub::session_ref(ed, id).is_some() && self.includes(ed, id) => {
                Some(chosen)
            }
            Recipient::NewHere => Some(chosen),
            _ => None,
        }
    }

    async fn pick(
        self,
        core: &AsyncCx,
        inv: &Invocation,
        prompt: &'static str,
    ) -> Result<Recipient, CmdError> {
        if matches!(self, Self::All) && !core.read(|r| hub::each(r.editor()).next().is_some())? {
            return Err(CmdError::user("No agent session"));
        }
        let chosen = session::pick_named_with(core, Asker::of(inv), self.name(), |spec| {
            spec.prompt = Arc::from(prompt);
            if matches!(self, Self::Local) {
                // A state change rebuilds an open picker. Keep its transport restriction.
                spec.source = Rc::new(self);
                spec.refresh = Some(Rc::new(move |_, _| Ok(self.spec())));
            }
        })
        .await?;
        let Choice::Candidate(c) = chosen else {
            return Err(CmdError::Quit);
        };
        core.read(|r| self.resolve(r.editor(), &c))?.ok_or_else(hub::gone)
    }
}

impl Source for Agents {
    fn name(&self) -> &str {
        match self {
            Self::All => "select-agents",
            Self::Recipients | Self::Local => "send-agents",
        }
    }

    fn category(&self) -> Category {
        Category::Buffer
    }

    fn literal_query(&self) -> bool {
        true
    }

    fn debounce(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> CmdResult {
        const NEW_HERE: &str = "Start a new agent here";

        let ed = cx.editor();
        let query = req.input.to_lowercase();
        let fits_query = |text: &str| {
            let text = text.to_lowercase();
            query.split_whitespace().all(|word| text.contains(word))
        };
        let mut candidates = Vec::new();
        for s in hub::sessions(ed) {
            if !self.includes(ed, s.id) {
                continue;
            }
            let name = s.name(ed);
            let mut row = Candidate::new(name.as_str());
            let (state, place) = if let Some(b) = s.surface.buffer() {
                let Some(state) = ned_core::buffer::state::buffer_state(ed, b) else {
                    continue;
                };
                let Some(entry) = Entry::of(ed, b).filter(|entry| entry.agent == Some(s.id)) else {
                    continue;
                };
                row = row.with_key(entry.key()).with_target(Target::Buffer(b));
                (row.icon, row.icon_face) = state.icon.unzip();
                let place = state.detail(ed, b, false);
                let label = state.label;
                row.marks.push((label.clone().into(), state.face));
                (label, place)
            } else {
                row = row
                    .with_key(format!("agent-{}", s.id.to_wire()))
                    .with_target(Target::Custom(Arc::new(Recipient::Session(s.id))));
                let label = crate::notify::agent_status(&s, &name);
                if s.state == AgentState::Working {
                    row.icon = Some(ned_display::Icon::SPINNER);
                    row.icon_face = crate::notify::faces(ed).map(|f| f.outside_spinner);
                } else {
                    row.icon = Some(crate::list::row::icon(s.state));
                }
                let place = format!("{label}  outside ned");
                (label, place)
            };
            if query.is_empty() || fits_query(&format!("{name} {state} {place}")) {
                candidates.push(row.with_annotation(place));
            }
        }
        if !matches!(self, Self::All) && fits_query(NEW_HERE) {
            candidates.push(
                Candidate::new(NEW_HERE)
                    .with_key(NEW_HERE)
                    .with_target(Target::Custom(Arc::new(Recipient::NewHere))),
            );
        }
        ned_complete::source::deliver(cx, sink, CandidateBatch(candidates));
        Ok(())
    }
}

pub(crate) fn refresh(cx: &mut Cx<'_>) {
    for picker in [Agents::All, Agents::Recipients] {
        session::rebuild(cx, picker.name());
    }
}

async fn selected_shell(
    core: &AsyncCx,
    inv: &Invocation,
    source: BufferId,
    choose: bool,
) -> Result<Option<Entry>, CmdError> {
    let current = live_actions::current_entry(core, inv).await?;
    core.read(|r| {
        let ed = r.editor();
        if let Some((e, _)) = current {
            e.check(ed)?;
            return if e.agent.is_none() && e.running(ed) {
                Ok(Some(e))
            } else {
                Err(CmdError::user("Choose a running terminal row"))
            };
        }
        if choose {
            return Ok(None);
        }
        let root = project(ed, source);
        Ok(ed
            .ext
            .get::<Targets>()
            .and_then(|t| t.shells.get(&root))
            .copied()
            .filter(|e| e.check(ed).is_ok() && e.running(ed))
            .or_else(|| suggested(ed, source, inv.view, false)))
    })?
}

async fn pick_shell(core: &AsyncCx, inv: &Invocation) -> Result<Entry, CmdError> {
    if !core.read(|r| {
        manager::buffers(r.editor())
            .iter()
            .any(|b| Entry::of(r.editor(), *b).is_some_and(|e| e.agent.is_none() && e.running(r.editor())))
    })? {
        return Err(CmdError::user("No running terminal to send to"));
    }
    let entry = crate::live_rows::pick(core, inv, "live-shells").await?;
    core.read(|r| (entry.agent.is_none() && entry.running(r.editor())).then_some(entry))?
        .ok_or_else(|| CmdError::user("That terminal has closed"))
}

pub(crate) fn agent_origin(ed: &Editor, inv: &Invocation) -> ViewId {
    live_actions::picker(ed, inv.frame).map_or(inv.view, |(view, _)| view)
}

/// Window placement uses the selected window. Live keeps its own side window.
pub(crate) fn select_origin(cx: &mut Cx<'_>, inv: &Invocation, view: ViewId) -> CmdResult {
    if view != inv.view {
        ned_core::view::ops::select(cx.editor(), view)?;
    }
    Ok(())
}

pub(crate) async fn set(core: AsyncCx, inv: Invocation, agents: bool) -> CmdResult {
    let (view, source) = core.update(|cx| {
        let ed = cx.editor();
        let view = agent_origin(ed, &inv);
        let buffer = ned_core::view::flushed_buffer_of(ed, view)?;
        let panel = if agents {
            live_panel::existing(ed) == Some(buffer)
        } else {
            live_panel::at(ed, view).is_some()
        };
        if panel && let Some(main) = ned_core::view::side::main_window(ed, view) {
            let source = live::origin_buffer(ed, main).unwrap_or(ed.views[main].buffer);
            return Ok::<_, CmdError>((main, source));
        }
        Ok((view, buffer))
    })??;
    if agents {
        let recipient = agent(&core, &inv, source, true, true).await?;
        let target = core.update(|cx| PendingTarget::new(cx.editor(), source))?;
        let id = match recipient {
            Recipient::Session(id) => id,
            Recipient::NewHere => {
                let origin = core.update(|cx| Place::source(cx.editor(), &inv))?;
                let (mut spec, adapter) = hub::command_spec(&core, &inv, source, view, hub::At::Here).await?;
                let connection = if let Some(adapter) = adapter {
                    let Some(connection) =
                        acp::session::prepare(&core, Asker::of(&inv), adapter, &spec.kind, &spec.cwd).await?
                    else {
                        return Ok(());
                    };
                    Some(connection)
                } else {
                    None
                };
                core.update(|cx| {
                    if origin.is_none() || Place::source(cx.editor(), &inv) != origin {
                        spec.placement = manager::Placement::Hidden;
                    }
                    hub::start_chosen(cx, &inv, spec, connection, view, source)
                })??
            }
        };
        core.update(|cx| {
            if !can_receive(cx.editor(), id) {
                return Err(hub::gone());
            }
            if !target.remember(cx.editor(), id) {
                return Ok(());
            }
            let name = hub::name_of(cx.editor(), id).unwrap_or_default();
            cx.editor().message_literal(format!("Send target: {name}"));
            Ok::<_, CmdError>(())
        })??;
    } else {
        let e = match selected_shell(&core, &inv, source, true).await? {
            Some(e) => e,
            None => pick_shell(&core, &inv).await?,
        };
        core.update(|cx| {
            remember(cx.editor(), source, e);
            let label = cx
                .editor()
                .buffers
                .get(e.buffer)
                .map(|b| b.name().clone())
                .ok_or_else(hub::gone)?;
            cx.editor().message_literal(format!("Send target: {label}"));
            Ok::<_, CmdError>(())
        })??;
    }
    Ok(())
}

async fn send_terminal(core: AsyncCx, inv: Invocation, args: Args) -> CmdResult {
    if args.get(0).is_some() {
        return core.update(|cx| ned_term::bypass::send_keys(cx, &inv, &args))?;
    }
    let (sender, source, region) = core.update(|cx| {
        let ed = cx.editor();
        let v = agent_origin(ed, &inv);
        let b = ned_core::view::flushed_buffer_of(ed, v)?;
        if live_panel::at(ed, v).is_some() {
            let (sender, b, range) = live::selection(ed, v)?;
            Ok::<_, CmdError>((sender, b, Some(range)))
        } else {
            let sels = &ed.views[v].sels;
            Ok((v, b, ned_core::select::ops::active_region(sels, sels.primary())))
        }
    })??;
    // Resolve a Live row before history I/O can move point to a different job. If the
    // user still needs to choose, take the text before opening the picker.
    let selected = selected_shell(&core, &inv, source, false).await?;
    let text = ned_term::copy::selection_text(&core, source, sender, region, &inv.cancel).await?;
    let e = match selected {
        Some(e) => e,
        None => pick_shell(&core, &inv).await?,
    };
    core.update(|cx| paste_terminal(cx, sender, source, e, text))?
}

/// Without bracketed paste a line break presses Enter. Drop the terminator of a single line only.
fn paste_input(text: String, brackets: bool) -> (TermInput, usize) {
    let plain = |s: &str| (TermInput::Paste(s.into()), s.lines().count());
    if !text.contains(['\n', '\r']) {
        return plain(&text);
    }
    if !brackets
        && let Some(line) = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix(['\r', '\n']))
        && !line.contains(['\n', '\r'])
    {
        return plain(line);
    }
    let lines = text.lines().count();
    (TermInput::BracketedPaste(text.into()), lines)
}

pub(crate) fn paste_terminal(
    cx: &mut Cx<'_>,
    sender: ViewId,
    source: BufferId,
    entry: Entry,
    text: String,
) -> CmdResult {
    entry.check(cx.editor())?;
    let brackets =
        manager::terminal(cx.editor(), entry.buffer).is_some_and(|term| term.modes().load().bracketed_paste);
    let (input, lines) = paste_input(text, brackets);
    manager::send_in_turn(cx, entry.buffer, input)?;
    remember(cx.editor(), source, entry);
    ned_term::placement::show_unselected(cx, sender, entry.buffer);
    let name = cx
        .editor()
        .buffers
        .get(entry.buffer)
        .ok_or_else(hub::gone)?
        .name()
        .clone();
    cx.editor().message_literal(manager::sent_message(lines, &name));
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for picker in [Agents::All, Agents::Recipients] {
        session::define_picker(
            reg,
            PickerDef {
                name: Arc::from(picker.name()),
                build: Rc::new(move |_, _| Ok(picker.spec())),
            },
        )?;
    }
    reg.command(CommandDef::anywhere(
        "terminal.send",
        "Paste the primary selection or current line into a terminal and show it. Focus stays in the sending window. A key argument sends that key in the current terminal.",
        Handler::Async(|core, inv, args| Box::pin(send_terminal(core, inv, args))),
    ))?;
    reg.command(CommandDef::anywhere(
        "agents.send_target",
        "Choose the agent that receives this project's context or start a new one here.",
        Handler::Async(|c, i, _| Box::pin(set(c, i, true))),
    ))?;
    reg.command(CommandDef::anywhere(
        "terminal.send_target",
        "Choose the terminal that receives this project's text.",
        Handler::Async(|c, i, _| Box::pin(set(c, i, false))),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "ghostty")]
    #[test]
    fn a_send_waiting_for_terminal_text_cannot_follow_a_replacement_live_row() {
        use crate::first_prompt::tests::{invocation, terminals};
        use ned_display::TermState;
        use ned_text::{RegionState, Selection};
        use ned_vt::TerminalBackend;

        let mut h = terminals();
        let edit = h.update(invocation);
        let spec = manager::TermSpec {
            name: "recipient".into(),
            kind: manager::TermKind::Command,
            argv: ned_platform::test_tools::posix_argv(&["sleep", "60"]),
            cwd: h.fixture().dir().to_owned(),
            env: vec![],
            placement: manager::Placement::Hidden,
            state: TermState::Char,
            follow: false,
        };
        let recipient = h.update(|cx| manager::spawn(cx, spec.clone())).unwrap();
        // The harness installs the library's commands. The panel and its typed
        // row payloads must belong to the same crate instance as send_terminal.
        h.update(|cx| live_panel::panel(cx, true)).unwrap();
        let inv = h.update(invocation);
        let panel = inv.view;
        let source = h.update(|cx| {
            let source = manager::spawn(
                cx,
                manager::TermSpec {
                    name: "source".into(),
                    ..spec
                },
            )
            .unwrap();
            cx.editor().show_buffer(edit.view, source);
            manager::set_state(cx, source, TermState::Copy).unwrap();
            source
        });
        let term = h.update(|cx| manager::terminal(cx.editor(), source)).unwrap();
        term.feed_first("selected text\r\n".repeat(7000).into_bytes());
        h.wait_for(
            |_| term.with_backend(|vt| vt.scrollbar().total >= 7000),
            std::time::Duration::from_secs(10),
        )
        .unwrap();
        h.run("read history", move |core| async move {
            ned_core::buffer::external::materialize(&core, source).await
        })
        .unwrap()
        .unwrap();
        h.update(|cx| {
            live_panel::set_filter(cx, "recipient".into()).unwrap();
            let ed = cx.editor();
            ed.flush(source);
            assert_eq!(live_panel::at(ed, panel).unwrap().buffer, recipient);
            let text = ed.buffers.get(source).unwrap().text();
            let head = text.line_range(6000).start;
            let sels = &mut ed.views[edit.view].sels;
            sels.set(
                0,
                Selection {
                    mark: Some(0),
                    ..Selection::at(head)
                },
            );
            sels.set_region(RegionState::Active);
        });
        let result = h.run("send", move |core| async move {
            let budget = core.services().cpu.budget();
            let permits: Vec<_> =
                std::iter::from_fn(|| budget.try_acquire(ned_base::Prio::Interactive)).collect();
            let mut send = std::pin::pin!(send_terminal(core.clone(), inv, Args::default()));
            assert!(futures_util::poll!(&mut send).is_pending());
            core.update(|cx| {
                cx.editor().kill_buffer(recipient);
                live_panel::set_filter(cx, String::new()).unwrap();
                assert_eq!(live_panel::at(cx.editor(), panel).unwrap().buffer, source);
            })
            .unwrap();
            drop(permits);
            send.await
        });
        assert_eq!(
            result.unwrap().unwrap_err().to_string(),
            "That Live entry has closed or restarted"
        );
    }

    #[test]
    fn a_send_never_presses_enter_in_a_program_that_brackets_no_paste() {
        let line = |text: &str| TermInput::Paste(text.into());
        let block = |text: &str| TermInput::BracketedPaste(text.into());
        assert_eq!(paste_input("\n".into(), false), (line(""), 0));
        for (text, unbracketed, bracketed) in [
            ("echo a", line("echo a"), line("echo a")),
            ("echo a\n", line("echo a"), block("echo a\n")),
            ("echo a\r\n", line("echo a"), block("echo a\r\n")),
            ("echo a\n\n", block("echo a\n\n"), block("echo a\n\n")),
            ("a\nb", block("a\nb"), block("a\nb")),
            ("a\rb\n", block("a\rb\n"), block("a\rb\n")),
        ] {
            assert_eq!(paste_input(text.into(), false).0, unbracketed, "{text:?}");
            assert_eq!(paste_input(text.into(), true).0, bracketed, "{text:?}");
        }
    }

    #[test]
    fn a_picked_session_cannot_follow_a_restart_in_the_same_buffer() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").expect("scratch");
            let first = hub::attach(cx, b, "claude".into());
            let picked = Candidate::new("claude")
                .with_key(Entry::of(cx.editor(), b).expect("entry").key())
                .with_target(Target::Buffer(b));
            assert!(Agents::Recipients.resolve(cx.editor(), &picked).is_some());
            hub::end(cx, first);
            let second = hub::attach(cx, b, "claude".into());
            assert_ne!(second, first);
            assert!(Agents::Recipients.resolve(cx.editor(), &picked).is_none());
            assert!(Agents::All.resolve(cx.editor(), &picked).is_none());
        });
    }
}
