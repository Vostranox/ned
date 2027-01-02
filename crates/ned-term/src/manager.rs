// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Manage terminal buffers and their PTY jobs. A restart keeps the buffer and terminal IDs
//! but replaces the program's shared record. During a write sequence, withdraw the UI route
//! so the core can queue typing behind the command.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_api::server::identity::{self, Grant};
use ned_api::server::policy::CallerClass;
use ned_base::{BufferId, CancelToken, InputSeq, JobId, Prio, SubId, TermId, ViewId};
use ned_core::buffer::{BufferKind, BufferSpec, kind};
use ned_core::editor::RouteChange;
use ned_core::event::kinds::EventKind;
use ned_core::project::ask::{self, Ready, Use};
use ned_core::project::{config, root};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::runtime::TaskScope;
use ned_core::session::recipe::{Restoring, text_field};
use ned_core::session::restore as session_restore;
use ned_core::shell::ShellKind;
use ned_core::term::{PreparedTerminal, TermWaker};
use ned_core::value::{Handle, Value};
use ned_core::view::frame::metrics_of_view;
use ned_core::view::{ops, side};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::{KeyInput, Logical, MetricsTable, Mods, NamedKey, TermOverlay, TermState};
use ned_platform::env::shell::interactive_shell;
use ned_platform::remote::wsl::{self, Feature};
use ned_proc::{ExitInfo, JobHandle};
use ned_vt::{Backend, PromptKind, ShellCommand, TermSize, TerminalBackend};
use parking_lot::Mutex;
use slotmap::SlotMap;
use smallvec::SmallVec;
use tokio::sync::oneshot;

use crate::bypass::{self, Typed};
use crate::record::{Links, Outgoing, TermEvent, TerminalShared};
use crate::{async_shell, env, lifecycle, links, placement, profiles, pty_handler, state};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TermKind {
    Shell,
    Command,
    /// Agent manifest name.
    Agent(Arc<str>),
    AsyncShell,
    /// An agent's sign-in program: a real terminal without the exports of terminals and agents, so the
    /// program cannot also report itself through ned's hooks or IDE connection. It is not restored.
    Login,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Placement {
    #[default]
    Popup,
    Window,
    Tab,
    Hidden,
}

#[derive(Clone, Debug)]
pub struct TermSpec {
    /// The name part of `PROJECT/NAME`.
    pub name: Arc<str>,
    pub kind: TermKind,
    /// Empty selects the user's shell.
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    /// Variables set (`Some`) or removed (`None`) after the project's environment.
    pub env: Vec<(OsString, Option<OsString>)>,
    pub placement: Placement,
    pub state: TermState,
    pub follow: bool,
}

impl TermSpec {
    /// An explicit shell keeps its launch and exit policy but can return to a prompt.
    pub(crate) fn program_kind(&self) -> TermKind {
        if self.kind == TermKind::Command
            && let Some((program, args)) = self.argv.split_first()
            && interactive_shell(program, args)
        {
            return TermKind::Shell;
        }
        self.kind.clone()
    }

    pub(crate) fn user_shell(&self) -> bool {
        self.kind == TermKind::Shell && self.argv.is_empty()
    }

    pub(crate) fn integrates(&self, dir: &Path) -> bool {
        self.user_shell() && !ned_platform::fs::ssh::is_remote(dir)
    }

    /// Where the process runs. The buffer keeps the project's directory for settings and trust.
    pub(crate) fn job_dir(&self) -> Cow<'_, Path> {
        if self.user_shell() {
            wsl::job_dir(Feature::Terminal, &self.cwd)
        } else if self.kind == TermKind::AsyncShell {
            wsl::job_dir(Feature::Shell, &self.cwd)
        } else {
            Cow::Borrowed(&self.cwd)
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TermInput {
    Text(Arc<str>),
    /// Text pasted (bracketed when the program asked for it).
    Paste(Arc<str>),
    /// A paste that must not turn line breaks into submit keys.
    BracketedPaste(Arc<str>),
    /// A complete tap encoded in the program's current keyboard mode.
    Key(KeyInput),
    Bytes(Arc<[u8]>),
}

/// The inspector uses `tpgid` where available and infers the job on a pseudoconsole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Foreground {
    pub pid: u32,
    pub argv: Vec<OsString>,
    /// The leader comes first when found and may be the only member the platform can report.
    pub members: Vec<(u32, Vec<OsString>, Option<PathBuf>)>,
}

impl Foreground {
    /// A single remaining program can identify a pipeline that outlived its producer.
    pub(crate) fn program_argv(&self) -> &[OsString] {
        let mut known = self.members.iter().filter(|(_, argv, _)| !argv.is_empty());
        if self.argv.is_empty()
            && let (Some((_, argv, _)), None) = (known.next(), known.next())
        {
            return argv;
        }
        &self.argv
    }

    /// The shell can exec another program without giving up its PID.
    pub(crate) fn is_program(&self) -> bool {
        self.argv
            .split_first()
            .is_some_and(|(program, args)| !interactive_shell(program, args))
    }
}

/// Receives each terminal event on the core thread just after the manager handles it.
pub type TermListener = Rc<dyn Fn(&mut Cx<'_>, BufferId, &TermEvent)>;

const DEFAULT_GRID: (u16, u16) = (80, 24);

pub fn launch_spec(ed: &Editor, b: BufferId) -> Option<&TermSpec> {
    Some(&entry(ed, b)?.spec)
}

/// A closing buffer stays available to exit handlers until they finish.
pub fn closing(ed: &Editor, b: BufferId) -> bool {
    entry(ed, b).is_some_and(|entry| entry.closing)
}

#[derive(Default)]
pub(crate) struct TerminalManager {
    ids: SlotMap<TermId, BufferId>,
    entries: HashMap<BufferId, Entry>,
    /// A terminal waiting for a window or project trust. Dropping the senders cancels every waiter.
    starting: HashMap<BufferId, (TermId, Vec<tokio::sync::oneshot::Sender<()>>)>,
    pending: Vec<PendingLaunch>,
    order: Vec<BufferId>,
    listeners: SlotMap<SubId, Listener>,
    /// Cache by view so switching terminals without a resize still gives the new PTY the right grid.
    view_grids: RefCell<HashMap<ViewId, TermSize>>,
}

pub(crate) struct Entry {
    pub(crate) id: TermId,
    pub(crate) mouse: Option<ned_vt::MouseEncoder>,
    pub(crate) shared: Arc<TerminalShared>,
    pub(crate) spec: TermSpec,
    /// The selected command and execution directory, retained across restarts.
    pub(crate) launch: env::Launch,
    pub(crate) input_file: Option<crate::shell_integration::InputFile>,
    /// Each request reserves its own number before it can start writing a draft.
    pub(crate) input_serial: u64,
    /// Keep both the draft and the submission guard across a failed handover.
    pub(crate) pending_edit: Option<crate::line::PendingEdit>,
    pub(crate) overlay: Arc<TermOverlay>,
    pub(crate) title: Option<Arc<str>>,
    pub(crate) exit: Option<ExitInfo>,
    pub(crate) closing: bool,
    /// Whether the primary shell has reported a prompt or an execution boundary.
    pub(crate) marked: bool,
    pub(crate) activity: Option<ShellCommand>,
    command_number: u64,
    pending_cd: Option<PendingCd>,
    foreground: SampledForeground,
    draft: Option<Draft>,
    writes: u32,
    /// Which new keys can pass the pending writes without draining earlier typing.
    during_write: DuringWrite,
    /// Queue typing and write sequences together so neither can overtake the other.
    held: std::collections::VecDeque<Held>,
}

struct PendingCd {
    number: u64,
    after: u64,
    input: Option<Arc<str>>,
    dir: PathBuf,
}

impl Entry {
    pub(crate) fn sent_cd(&mut self, number: u64, input: &Arc<str>, dir: &Path) {
        // Two writes before the first echo do not identify two command blocks.
        if let Some(old) = self.pending_cd.as_mut().filter(|cd| cd.number == number) {
            old.input = None;
            return;
        }
        self.pending_cd = Some(PendingCd {
            number,
            after: self.shared.content_seq(),
            input: Some(Arc::clone(input)),
            dir: dir.to_owned(),
        });
    }

    fn confirmed_cd(&mut self, dir: &Path, seq: u64) -> bool {
        let number = self.command_number;
        let Some(cd) = self
            .pending_cd
            .take_if(|cd| seq > cd.after && number >= cd.number)
        else {
            return false;
        };
        let (Some(input), Some(command)) = (cd.input, &self.activity) else {
            return false;
        };
        number == cd.number
            && dir == cd.dir
            && command.line.as_deref() == Some(input.trim_end_matches('\r'))
            && matches!(command.finished, Some((_, Some(0))))
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.shared.close_outbox();
    }
}

enum SampledForeground {
    Unseen,
    /// The shell took back the terminal, possibly to run a builtin on the same line.
    Shell,
    Job {
        identity: (u32, Option<u64>),
        argv: Vec<OsString>,
        /// The shell or launcher supplied the command line, so only the display follows exec.
        reported: bool,
    },
}

/// A pseudoconsole can only infer foreground ownership. A live input
/// mark takes precedence over a background worker in the shell's tree.
pub(crate) fn at_input_prompt(vt: &Backend) -> bool {
    vt.screen() == ned_vt::Screen::Primary && vt.cursor_at_prompt() && vt.shell_input().is_some()
}

/// Cmd marks the start of input but never the start of output. Its previous input mark
/// survives while the child runs, even when the cursor has left the input line.
fn shell_has_prompt(vt: &Backend, program: &OsStr) -> bool {
    at_input_prompt(vt)
        && (ShellKind::of(program) != ShellKind::Cmd || crate::osc133::waiting_input(vt).is_some())
}

pub fn activity(ed: &Editor, buffer: BufferId) -> Option<&ShellCommand> {
    entry(ed, buffer)?.activity.as_ref()
}

/// An alternate screen identifies an interactive program for display only.
/// Its command still runs until the shell or PTY reports completion.
pub fn full_screen_program(ed: &Editor, buffer: BufferId) -> Option<String> {
    let entry = entry(ed, buffer)?;
    if entry.exit.is_some() || !profiles::alternate_screen(ed, buffer) {
        return None;
    }
    if let SampledForeground::Job { argv, .. } = &entry.foreground
        && let Some(program) = argv.first()
    {
        return Some(program_name(program));
    }
    // A shell can report the command even when the remote process isn't visible.
    if entry.spec.program_kind() == TermKind::Shell
        && let Some(command) = entry.activity.as_ref().filter(|c| c.finished.is_none())
        && let Some(line) = command.line.as_deref()
        && let Some(program) = ned_platform::env::shell::command_program(line)
    {
        return Some(ned_platform::env::shell::program_name(program).to_owned());
    }
    Some(program_name(&entry.launch.program))
}

pub fn activity_label(ed: &Editor, buffer: BufferId) -> Option<Arc<str>> {
    let entry = entry(ed, buffer)?;
    let command = entry.activity.as_ref().filter(|c| c.finished.is_none())?;
    let argv = match &entry.foreground {
        SampledForeground::Job { argv, .. } => argv,
        SampledForeground::Shell => return None,
        SampledForeground::Unseen
            if matches!(
                entry.spec.program_kind(),
                TermKind::Command | TermKind::Login | TermKind::AsyncShell
            ) =>
        {
            &entry.spec.argv
        }
        SampledForeground::Unseen => return command.line.clone(),
    };
    activity_line(argv).or_else(|| command.line.clone())
}

/// Return whether to sample again. The program can change without writing output.
pub fn observed_foreground(
    cx: &mut Cx<'_>,
    b: BufferId,
    sample: Option<(u32, &HintedForeground)>,
    sampled: Instant,
) -> bool {
    let Some(entry) = entry_mut(cx.editor(), b) else {
        return false;
    };
    if matches!(entry.spec.kind, TermKind::Agent(_)) || entry.exit.is_some() {
        return false;
    }
    let running = entry.activity.as_ref().filter(|c| c.finished.is_none());
    let Some((leader, fg)) = sample else {
        return running.is_some();
    };
    if entry.activity.as_ref().is_some_and(|cmd| {
        cmd.finished.is_some_and(|(end, _)| end >= sampled)
            || cmd.started.is_some_and(|start| start > sampled)
    }) {
        return running.is_some();
    }
    let shell_back = match entry.spec.program_kind() {
        TermKind::Shell if fg.job.pid == leader => {
            ned_platform::fs::ssh::is_remote(&entry.launch.cwd) || !fg.job.is_program()
        }
        TermKind::Shell if ned_platform::RUNNING_ON_WINDOWS && entry.marked => {
            // A resize can hold the engine. Leave activity alone until the next sample.
            let Some(vt) = entry.shared.engine().try_lock() else {
                return true;
            };
            shell_has_prompt(&vt, &entry.launch.program)
        }
        _ => false,
    };
    if shell_back {
        let SampledForeground::Job { reported, .. } = entry.foreground else {
            return running.is_some();
        };
        entry.foreground = SampledForeground::Shell;
        // A reported command keeps its clock until the shell gives its exit status.
        if !reported
            && let Some(command) = &mut entry.activity
            && command.finished.is_none()
        {
            command.finished = Some((Instant::now(), None));
        }
    } else {
        let identity = (fg.job.pid, fg.start_token);
        let (reported, keep_start) = match &entry.foreground {
            SampledForeground::Job {
                identity: previous,
                argv,
                reported,
            } => {
                let same = *previous == identity;
                if same && (fg.job.argv.is_empty() || *argv == fg.job.argv) {
                    profiles::observe_program(cx, b, &fg.job, sampled);
                    return true;
                }
                (*reported, same)
            }
            _ => (running.is_some_and(|c| c.line.is_some()), true),
        };
        if !reported {
            let started = running.filter(|_| keep_start).and_then(|c| c.started);
            entry.activity = Some(ShellCommand {
                line: (!fg.job.argv.is_empty())
                    .then(|| fg.job.argv.join(OsStr::new(" ")).to_string_lossy().into()),
                cwd: running.and_then(|c| c.cwd.clone()),
                started: Some(started.unwrap_or(sampled)),
                finished: None,
            });
        }
        entry.foreground = SampledForeground::Job {
            identity,
            argv: fg.job.argv.clone(),
            reported,
        };
    }
    let pending = entry.activity.as_ref().is_some_and(|c| c.finished.is_none());
    if shell_back {
        // A shell with an empty prompt can return without another PTY event.
        // This is the last sample. Recheck even if a read of the old job is pending.
        profiles::read_foreground(cx, b);
    } else {
        profiles::observe_program(cx, b, &fg.job, sampled);
    }
    crate::osc133::exit_note(cx.editor(), b, None);
    ned_core::buffer::state::state_changed(cx);
    pending
}

struct Listener {
    buffer: BufferId,
    listener: TermListener,
}

pub(crate) fn entry(ed: &Editor, b: BufferId) -> Option<&Entry> {
    ed.ext.get::<TerminalManager>()?.entries.get(&b)
}

/// OSC 7 changes the buffer's directory but leaves the launch directory intact.
pub(crate) fn start_dir(ed: &Editor, b: BufferId) -> PathBuf {
    entry(ed, b).map_or_else(|| crate::api::dir_of(ed, b), |entry| entry.launch.cwd.clone())
}

pub(crate) fn entry_mut(ed: &mut Editor, b: BufferId) -> Option<&mut Entry> {
    ed.ext.get_mut::<TerminalManager>()?.entries.get_mut(&b)
}

/// The terminal buffers, oldest first.
pub fn buffers(ed: &Editor) -> &[BufferId] {
    ed.ext.get::<TerminalManager>().map_or(&[], |m| &m.order)
}

pub(crate) fn live(ed: &Editor, b: BufferId) -> Result<Arc<TerminalShared>, CmdError> {
    let entry = entry(ed, b).ok_or_else(not_terminal)?;
    if !lifecycle::program_running(entry) {
        return Err(CmdError::user(format!(
            "{}: the process has exited",
            buffer_label(ed, b)
        )));
    }
    Ok(Arc::clone(&entry.shared))
}

pub(crate) fn not_terminal() -> CmdError {
    CmdError::user("Not a terminal buffer")
}

pub(crate) fn buffer_label(ed: &Editor, b: BufferId) -> Arc<str> {
    ed.buffers
        .get(b)
        .map_or_else(|| Arc::from("terminal"), |buffer| Arc::clone(buffer.name()))
}

pub fn sent_message(lines: usize, name: &str) -> String {
    let unit = if lines == 1 { "line" } else { "lines" };
    format!("Sent {lines} {unit} to {name}")
}

/// The buffer can be returned while project trust is pending. Startup may still fail.
pub fn spawn(cx: &mut Cx<'_>, spec: TermSpec) -> Result<BufferId, CmdError> {
    spawn_named(cx, spec, None)
}

/// The starting project and send destination belong to the buffer across program restarts.
pub(crate) struct LaunchProject {
    pub(crate) root: PathBuf,
    pub(crate) destination: Option<Arc<str>>,
}

struct PendingLaunch {
    buffer: BufferId,
    program: Arc<str>,
    base: Option<String>,
}

type ProjectResolved = fn(&mut Cx<'_>, BufferId, PathBuf);

#[derive(Default)]
struct StartNames<'a> {
    project: Option<&'a Path>,
    requested: Option<&'a str>,
    saved: Option<&'a Restoring>,
    resolved: Option<ProjectResolved>,
}

/// Restore history before the first output. Never replay the suggested input on restart.
#[derive(Default)]
pub(crate) struct Restored {
    pub(crate) history: Vec<u8>,
    pub(crate) suggestion: Option<Vec<String>>,
}

/// Reports the project root to the agent when a cold lookup finishes.
pub fn spawn_for_project(
    cx: &mut Cx<'_>,
    spec: TermSpec,
    project: Option<&Path>,
    saved: Option<&Restoring>,
    resolved: ProjectResolved,
) -> Result<BufferId, CmdError> {
    let placement = spec.placement;
    let names = StartNames {
        project,
        saved,
        resolved: Some(resolved),
        ..StartNames::default()
    };
    spawn_first(cx, spec, names, Restored::default(), |cx, b| {
        placement::show(cx, b, placement)
    })
}

pub(crate) fn restore(
    cx: &mut Cx<'_>,
    spec: TermSpec,
    what: &Restoring,
    restored: Restored,
) -> Result<BufferId, CmdError> {
    let names = StartNames {
        project: text_field(&what.data, "project").map(Path::new),
        requested: text_field(&what.data, "destination"),
        saved: Some(what),
        resolved: None,
    };
    spawn_first(cx, spec, names, restored, |_, _| None)
}

/// Run `show` before starting the program so the PTY can use the view's grid.
pub(crate) fn spawn_shown(
    cx: &mut Cx<'_>,
    spec: TermSpec,
    show: impl FnOnce(&mut Cx<'_>, BufferId) -> Option<ViewId>,
) -> Result<BufferId, CmdError> {
    spawn_first(cx, spec, StartNames::default(), Restored::default(), show)
}

/// Opens with a complete user-supplied name and keeps the program name for an automatic reset.
pub(crate) fn spawn_named(cx: &mut Cx<'_>, spec: TermSpec, name: Option<&str>) -> Result<BufferId, CmdError> {
    let requested = name
        .map(ned_core::prompt::clean_name)
        .transpose()?
        .filter(|n| !n.is_empty());
    let placement = spec.placement;
    let names = StartNames {
        requested,
        ..StartNames::default()
    };
    spawn_first(cx, spec, names, Restored::default(), |cx, b| {
        placement::show(cx, b, placement)
    })
}

fn project_root(ed: &Editor, dir: &Path) -> PathBuf {
    root::cached_root(ed, dir)
        .flatten()
        .map_or_else(|| root::normalize(dir), |r| r.dir)
}

/// Creation order includes restored placeholders, even when a later shell started first.
pub(crate) fn destination(ed: &Editor, dir: &Path, name: &str) -> Option<BufferId> {
    let project = project_root(ed, dir);
    ed.buffers.iter().find_map(|(id, buffer)| {
        if let Some(launch) = buffer.ext.get::<LaunchProject>() {
            return (launch.root == project
                && launch.destination.as_deref() == Some(name)
                && entry(ed, id).is_none_or(|e| !e.shared.exited()))
            .then_some(id);
        }
        if !session_restore::is_placeholder(buffer) {
            return None;
        }
        let saved = session_restore::placeholder_entry(ed, id)?;
        (saved.kind == crate::session::KIND
            && text_field(&saved.data, "project").map(Path::new) == Some(&project)
            && text_field(&saved.data, "destination") == Some(name))
        .then_some(id)
    })
}

/// Only the first launch owns a destination. Its duplicates stay independent on restore.
fn claim_destination(ed: &mut Editor, b: BufferId) {
    let Some(launch) = ed.buffers.get(b).and_then(|b| b.ext.get::<LaunchProject>()) else {
        return;
    };
    if let Some(name) = &launch.destination
        && let Some(owner) = destination(ed, &launch.root, name)
        && owner != b
        && let Some(launch) = ed
            .buffers
            .get_mut(b)
            .and_then(|b| b.ext.get_mut::<LaunchProject>())
    {
        launch.destination = None;
    }
}

fn spawn_first(
    cx: &mut Cx<'_>,
    spec: TermSpec,
    names: StartNames<'_>,
    restored: Restored,
    show: impl FnOnce(&mut Cx<'_>, BufferId) -> Option<ViewId>,
) -> Result<BufferId, CmdError> {
    let reserved = reserve(cx.editor(), &spec, &names);
    let view = show(cx, reserved.buffer);
    launch_reserved(cx, reserved, spec, names, restored, view)
}

/// Reserve the name and buffer now. The window can still fail before it has a surface.
pub(crate) fn prepare_window(
    cx: &mut Cx<'_>,
    spec: TermSpec,
    view: ViewId,
    requested: Option<&str>,
) -> PreparedTerminal {
    let names = StartNames {
        requested,
        ..StartNames::default()
    };
    let ed = cx.editor();
    let reserved = reserve(ed, &spec, &names);
    let buffer = reserved.buffer;
    ed.ext
        .get_or_default::<TerminalManager>()
        .starting
        .insert(buffer, (reserved.id, Vec::new()));
    let view = ed.show_buffer(view, buffer);
    PreparedTerminal {
        buffer,
        launch: Box::new(move |cx| {
            launch_reserved(
                cx,
                reserved,
                spec,
                StartNames::default(),
                Restored::default(),
                Some(view),
            )
            .map(drop)
        }),
    }
}

struct Reservation {
    buffer: BufferId,
    id: TermId,
    project: PathBuf,
    base: String,
    pending: bool,
    discover: bool,
}

fn reserve(ed: &mut Editor, spec: &TermSpec, names: &StartNames<'_>) -> Reservation {
    let StartNames {
        project: declared,
        requested,
        saved,
        ..
    } = *names;
    let dir = declared.unwrap_or(&spec.cwd);
    let project = declared.map_or_else(|| project_root(ed, dir), root::normalize);
    let known = root::cached_root(ed, dir).flatten().filter(|r| r.dir == project);
    let discover = saved.is_none()
        && !dir.as_os_str().is_empty()
        && known
            .as_ref()
            .is_none_or(|root| config::files(ed, &root.dir).is_none());
    let pending = saved.is_none()
        && (discover
            || ed
                .ext
                .get::<TerminalManager>()
                .is_some_and(|m| m.pending.iter().any(|p| p.program == spec.name)));
    let initial = known.map_or_else(|| root::dir_name(dir), |r| r.name);
    let base = format!("{initial}/{}", spec.name);
    let (name, automatic) = if let Some(saved) = saved {
        (
            saved.name.clone(),
            saved.automatic.clone().unwrap_or_else(|| saved.name.clone()),
        )
    } else {
        let automatic = ed.buffers.available_session_name(&base);
        let name = match requested {
            Some(name) if name != &*automatic || pending => ed.buffers.next_session_name(name),
            _ => automatic.clone(),
        };
        (name, automatic)
    };
    let manager = ed.ext.get_or_default::<TerminalManager>();
    let id = manager.ids.insert(BufferId::default());
    let b = ed.create_buffer(
        BufferSpec {
            kind: BufferKind::Terminal(id),
            ..BufferSpec::log(&name).tool(match spec.kind {
                TermKind::Agent(_) => kind::AGENT,
                _ => kind::TERMINAL,
            })
        }
        .in_dir(spec.cwd.clone()),
    );
    if pending {
        ed.buffers.pending_session_name(b, automatic, requested.is_some());
    } else {
        ed.buffers.remember_session_name(b, automatic);
    }
    let destination = if matches!(spec.kind, TermKind::Agent(_)) {
        None
    } else if saved.is_some() {
        requested.map(Arc::from)
    } else {
        Some(requested.map_or_else(|| spec.name.clone(), Arc::from))
    };
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(LaunchProject {
            root: project.clone(),
            destination,
        });
    }
    if let Some(slot) = ed
        .ext
        .get_mut::<TerminalManager>()
        .and_then(|m| m.ids.get_mut(id))
    {
        *slot = b;
    }
    Reservation {
        buffer: b,
        id,
        project,
        base,
        pending,
        discover,
    }
}

fn launch_reserved(
    cx: &mut Cx<'_>,
    reserved: Reservation,
    spec: TermSpec,
    names: StartNames<'_>,
    restored: Restored,
    view: Option<ViewId>,
) -> Result<BufferId, CmdError> {
    let Reservation {
        buffer: b,
        id,
        project,
        base,
        pending,
        discover,
    } = reserved;
    let program = spec.name.clone();
    let started = {
        let launch = env::Launch::resolve(cx, b, &spec);
        let command = launch.command_line();
        match ask::ready(cx, &spec.cwd, &Use::Process(&command)) {
            Ready::Now => start(cx, b, spec, launch, view, restored),
            Ready::Asking(asking) => {
                cx.editor()
                    .ext
                    .get_or_default::<TerminalManager>()
                    .starting
                    .entry(b)
                    .or_insert_with(|| (id, Vec::new()));
                asking.then_or(
                    cx,
                    move |cx| {
                        if cx.editor().buffers.get(b).is_none() {
                            forget(cx.editor(), b);
                            return;
                        }
                        // Trust may have enabled this project's terminal.shell or changed its environment.
                        let launch = env::Launch::resolve(cx, b, &spec);
                        let view = ned_core::list::target::shown(cx.editor(), b);
                        if let Err(err) = start(cx, b, spec, launch, view, restored) {
                            abandon(cx, b, id);
                            cx.editor().report_error("terminal", &err);
                        } else {
                            announce_draft(cx, b);
                        }
                    },
                    move |cx| abandon(cx, b, id),
                );
                Ok(())
            }
        }
    };
    if let Err(err) = started {
        abandon(cx, b, id);
        return Err(err);
    }
    if let Some(saved) = names.saved {
        saved.take_terminal_name(cx.editor(), b);
        announce_draft(cx, b);
    } else if pending {
        cx.editor()
            .ext
            .get_or_default::<TerminalManager>()
            .pending
            .push(PendingLaunch {
                buffer: b,
                program: program.clone(),
                base: (!discover).then_some(base),
            });
        if discover {
            discover_project(cx, b, project, names.project.is_some(), program, names.resolved);
        }
    } else {
        claim_destination(cx.editor(), b);
    }
    Ok(b)
}

/// Use the launch directory even if OSC 7 changes the buffer's directory during lookup.
fn discover_project(
    cx: &mut Cx<'_>,
    b: BufferId,
    dir: PathBuf,
    declared: bool,
    program: Arc<str>,
    resolved: Option<ProjectResolved>,
) {
    cx.spawn(TaskScope::Detached, "terminal.project", move |core| {
        Box::pin(async move {
            let project = root::named_project(&core, &dir, declared).await;
            let _ = core.update(|cx| {
                let ed = cx.editor();
                let (dir, name) = project.map_or_else(
                    || (dir.clone(), root::dir_name(&dir)),
                    |root| (root.dir, root.name),
                );
                if let Some(launch) = ed
                    .buffers
                    .get_mut(b)
                    .and_then(|buf| buf.ext.get_mut::<LaunchProject>())
                {
                    launch.root.clone_from(&dir);
                }
                finish_launches(ed, b, &program, &name);
                if let Some(resolved) = resolved {
                    resolved(cx, b, dir);
                }
            });
        })
    });
}

/// Assign numbers in opening order regardless of which project lookup finishes first.
fn finish_launches(ed: &mut Editor, b: BufferId, program: &str, name: &str) {
    let pending = &mut ed.ext.get_or_default::<TerminalManager>().pending;
    if let Some(launch) = pending.iter_mut().find(|p| p.buffer == b) {
        launch.base = Some(format!("{name}/{program}"));
    }
    if pending.iter().any(|p| &*p.program == program && p.base.is_none()) {
        return;
    }
    let mut launches = Vec::new();
    pending.retain_mut(|p| {
        if &*p.program != program {
            return true;
        }
        if let Some(base) = p.base.take() {
            launches.push((p.buffer, base));
        }
        false
    });
    ed.buffers.resolve_session_names(&launches);
    for (id, _) in launches {
        claim_destination(ed, id);
    }
}

/// Wait for the trust answer before starting any timeout for the program itself.
pub async fn started(core: &AsyncCx, b: BufferId) -> Result<(), CmdError> {
    let wait = core.update(|cx| {
        let manager = cx.editor().ext.get_mut::<TerminalManager>()?;
        let (_, waiting) = manager.starting.get_mut(&b)?;
        let (ready, wait) = tokio::sync::oneshot::channel();
        waiting.push(ready);
        Some(wait)
    })?;
    if let Some(wait) = wait {
        // Project trust asks from a detached task. A foreground command waiting for
        // that answer must let the prompt draw and accept its keys.
        let lane = core.open_lane();
        let answer = wait.await;
        drop(lane);
        answer.map_err(|_| CmdError::Cancelled)?;
    }
    Ok(())
}

fn abandon(cx: &mut Cx<'_>, b: BufferId, id: TermId) {
    forget(cx.editor(), b);
    if let Some(manager) = cx.editor().ext.get_mut::<TerminalManager>() {
        manager.ids.remove(id);
    }
    close_failed_split(cx.editor(), b);
    cx.editor().kill_buffer(b);
}

/// Trust and PTY startup can finish after the user has reused the split.
pub(crate) fn close_failed_split(ed: &mut Editor, b: BufferId) {
    let view = ed
        .views
        .iter()
        .find_map(|(id, v)| (v.buffer == b && v.made_for == Some(b)).then_some(id));
    if let Some(view) = view
        && ops::locate(ed, view).is_some_and(|loc| loc.place == ops::Place::Window)
        && side::side_of(ed, view).is_none()
    {
        let _ = ops::delete(ed, view);
    }
}

fn major_mode(kind: &TermKind) -> &'static str {
    match kind {
        TermKind::AsyncShell => async_shell::SHELL_OUTPUT_MODE,
        TermKind::Shell | TermKind::Command | TermKind::Agent(_) | TermKind::Login => state::TERM_MODE,
    }
}

pub(crate) fn start(
    cx: &mut Cx<'_>,
    b: BufferId,
    spec: TermSpec,
    launch: env::Launch,
    view: Option<ViewId>,
    restored: Restored,
) -> Result<(), CmdError> {
    let id = match cx.editor().buffers.get(b).map(|buffer| buffer.kind) {
        Some(BufferKind::Terminal(id)) => id,
        _ => return Err(not_terminal()),
    };
    // Mode listeners need the entry on the turn the mode events are dispatched.
    if entry(cx.editor(), b).is_none() {
        state::set_up(cx, b, major_mode(&spec.kind))?;
    }
    // OSC 7 may have moved a retained buffer to another project since the last launch.
    set_directory(cx.editor(), b, &spec.cwd);
    let size = initial_size(cx, view);
    let config = env::engine_config(cx.editor(), b, size);
    let engine =
        Backend::new(&config).map_err(|err| CmdError::user(format!("Cannot create a terminal: {err}")))?;
    let links = Links {
        core: cx.services().core.clone(),
        rt: cx.services().rt.clone(),
        waker: cx
            .editor()
            .ext
            .get::<TermWaker>()
            .cloned()
            .unwrap_or_else(TermWaker::inert),
        drain,
    };
    let shared = TerminalShared::new(id, engine, links);
    shared.set_visible(view.is_some());
    let preserve_screen = !restored.history.is_empty() && ned_platform::pty::PTY_CLEARS_SCREEN;
    shared.feed_first(restored.history);
    let token = typed_token(cx.editor(), &spec.kind)
        .map_err(|err| CmdError::user(format!("Cannot create a terminal: {err}")))?;
    let job_spec = env::job_spec(cx, b, id, &spec, &launch, size, token.as_deref());
    let restoring = restored.suggestion.is_some();
    let plain_prompt = restoring && crate::shell_integration::plain_sh(&cx.services().env, &job_spec);
    let sink = Box::new(pty_handler::PtySink::new(
        Arc::clone(&shared),
        &job_spec.cwd,
        preserve_screen,
        plain_prompt,
    ));
    let (job, input_file) = if spec.integrates(&job_spec.cwd) {
        crate::shell_integration::spawn(cx, b, job_spec, sink)
    } else {
        (cx.services().jobs.spawn(job_spec, sink), None)
    };
    known_to_api(cx, id, job.clone(), token);
    shared.attach(job);
    let initial = spec.state;
    let activity = matches!(
        spec.program_kind(),
        TermKind::Command | TermKind::Login | TermKind::AsyncShell
    )
    .then(|| ShellCommand {
        line: Some(launch.command_line().into()),
        cwd: None,
        started: Some(shared.started_at()),
        finished: None,
    });
    crate::osc133::exit_note(cx.editor(), b, None);
    let manager = cx.editor().ext.get_or_default::<TerminalManager>();
    let previous = manager.entries.insert(
        b,
        Entry {
            mouse: None,
            id,
            shared,
            spec,
            launch,
            input_file,
            input_serial: 0,
            pending_edit: None,
            overlay: Arc::new(TermOverlay::default()),
            title: None,
            exit: None,
            closing: false,
            marked: false,
            activity,
            command_number: 0,
            pending_cd: None,
            foreground: SampledForeground::Unseen,
            draft: restored.suggestion.map(|argv| Draft {
                argv,
                state: Arc::new(Mutex::new(DraftState::Waiting)),
            }),
            writes: 0,
            during_write: DuringWrite::Hold,
            held: Default::default(),
        },
    );
    if !manager.order.contains(&b) {
        manager.order.push(b);
    }
    // Register now because output can reach the core before the buffer's events.
    let first = previous.is_none();
    profiles::began(cx, b, first)?;
    links::began(cx, b, first)?;
    state::enter(cx, b, initial)?;
    if let Some((_, waiting)) = cx
        .editor()
        .ext
        .get_or_default::<TerminalManager>()
        .starting
        .remove(&b)
    {
        for ready in waiting {
            let _ = ready.send(());
        }
    }
    if previous.is_some() {
        emit(cx, b, "terminal.restarted", Vec::new());
    }
    Ok(())
}

struct Draft {
    argv: Vec<String>,
    // Cancellation and the final enqueue are serialized, without holding this
    // lock while the worker waits for the engine or the process inspector.
    state: Arc<Mutex<DraftState>>,
}

impl Drop for Draft {
    fn drop(&mut self) {
        *self.state.lock() = DraftState::Closed;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DraftState {
    Waiting,
    Checking,
    Manual,
    Closed,
}

/// The restored name and the shell must both be ready. Project trust can delay the shell.
fn announce_draft(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(job) = entry(ed, b)
        .filter(|e| e.draft.is_some())
        .and_then(|e| e.shared.job_handle())
        .cloned()
    else {
        return;
    };
    let label = buffer_label(ed, b);
    ed.message_literal(format!(
        "Waiting for the shell prompt in {label} (typing cancels insertion)"
    ));
    cx.spawn(TaskScope::Detached, "terminal.restore_input", move |core| {
        Box::pin(async move {
            let started = job.started().await;
            if started.is_ok() {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            let _shut = core.update(|cx| {
                let ed = cx.editor();
                let Some(entry) = entry(ed, b).filter(|entry| entry.shared.job() == job.id()) else {
                    return;
                };
                let Some(draft) = &entry.draft else { return };
                if *draft.state.lock() != DraftState::Waiting {
                    return;
                }
                let label = buffer_label(ed, b);
                let message = match started {
                    Err(err) => format!("{label}: {err}. Saved arguments: {:?}", draft.argv),
                    Ok(_) => draft_advice(ed, b, &label),
                };
                ed.message_literal(message);
            });
        })
    });
}

fn draft_advice(ed: &Editor, b: BufferId, label: &str) -> String {
    let line = draft_line(ed, b).unwrap_or_default();
    format!("{label}: use terminal.edit_input to edit the draft. Saved command: {line}")
}

/// Typing belongs to the running program, even before it prints its first prompt.
fn cancel_draft(ed: &mut Editor, b: BufferId) {
    if let Some(entry) = entry_mut(ed, b)
        && entry.draft.take().is_some()
    {
        ed.routing_changed(RouteChange::Transient);
    }
}

/// Editing explicitly takes the draft out of automatic delivery, including while the editor is open.
pub(crate) fn edit_draft(ed: &mut Editor, b: BufferId) -> Option<(JobId, Arc<str>)> {
    let entry = entry_mut(ed, b)?;
    let draft = entry.draft.as_mut()?;
    let mut state = draft.state.lock();
    if *state == DraftState::Closed {
        return None;
    }
    *state = DraftState::Manual;
    drop(state);
    let job = entry.shared.job();
    let line = draft_line(ed, b)?;
    Some((job, line))
}

pub(crate) fn has_draft(ed: &Editor, b: BufferId) -> bool {
    entry(ed, b).is_some_and(|entry| entry.draft.is_some())
}

fn draft_line(ed: &Editor, b: BufferId) -> Option<Arc<str>> {
    let draft = entry(ed, b)?.draft.as_ref()?;
    Some(Arc::from(ned_core::session::recipe::command_line(
        crate::api::shell_kind(ed, b)?,
        &draft.argv,
    )))
}

/// A prompt event only starts the foreground check. The PTY reader can already be past it.
fn offer_input(cx: &mut Cx<'_>, b: BufferId, marked: bool) {
    let Some(entry) = entry_mut(cx.editor(), b) else {
        return;
    };
    let Some(draft) = &mut entry.draft else { return };
    let mut state = draft.state.lock();
    if *state != DraftState::Waiting {
        return;
    }
    *state = DraftState::Checking;
    drop(state);
    let job = entry.shared.job();
    cx.spawn(TaskScope::Detached, "terminal.offer_input", move |core| {
        Box::pin(async move {
            if insert_draft(&core, b, job, marked, None).await.is_err() {
                let _ = core.update(|cx| {
                    let ed = cx.editor();
                    let Some(draft) = self::entry(ed, b)
                        .filter(|e| e.shared.job() == job)
                        .and_then(|e| e.draft.as_ref())
                    else {
                        return;
                    };
                    let mut state = draft.state.lock();
                    if *state == DraftState::Checking {
                        *state = DraftState::Manual;
                        drop(state);
                        ed.message_literal(draft_advice(ed, b, &buffer_label(ed, b)));
                    }
                });
            }
        })
    });
}

/// Even after editing, insert the draft as text without sending Enter.
pub(crate) async fn insert_draft(
    core: &AsyncCx,
    b: BufferId,
    job: JobId,
    marked: bool,
    edited: Option<Arc<str>>,
) -> Result<(), CmdError> {
    let changed = || CmdError::user("The shell is no longer waiting for this draft");
    let expected = if edited.is_some() {
        DraftState::Manual
    } else {
        DraftState::Checking
    };
    let (shared, state, line, remote) = core
        .read(|r| {
            let ed = r.editor();
            let entry = entry(ed, b)?;
            let draft = entry.draft.as_ref()?;
            if entry.shared.job() != job || entry.closing || entry.writes > 0 || !entry.held.is_empty() {
                return None;
            }
            let line = edited.or_else(|| draft_line(ed, b))?;
            let remote = ned_platform::fs::ssh::is_remote(&entry.launch.cwd);
            Some((Arc::clone(&entry.shared), Arc::clone(&draft.state), line, remote))
        })?
        .ok_or_else(changed)?;
    let inspector = Arc::clone(&core.services().inspector);
    let leader = shared
        .job_handle()
        .ok_or_else(changed)?
        .started()
        .await
        .map_err(|_| changed())?;
    // A reflow or history reader can hold the engine. Wait off the core and
    // keep the screen stable from the last check through enqueueing the text.
    crate::osc133::off_core(core, move || {
        if !owns_input(&*inspector, leader, remote, marked) {
            return Err(changed());
        }
        shared.with_backend(|vt| {
            if !draft_ready(vt, marked) || shared.exited() {
                return Err(changed());
            }
            let mut state = state.lock();
            if *state != expected {
                return Err(changed());
            }
            shared
                .write_input(line.as_bytes().to_vec())
                .map_err(|err| CmdError::user(format!("Cannot restore terminal input: {err}")))?;
            *state = DraftState::Closed;
            Ok(())
        })
    })
    .await??;
    core.update(|cx| {
        let ed = cx.editor();
        if entry(ed, b).is_some_and(|entry| entry.shared.job() == job) {
            cancel_draft(ed, b);
        }
    })?;
    Ok(())
}

/// A remote foreground identifies the transport, and a pseudoconsole can
/// only infer a foreground. In both cases the live input mark is decisive.
fn owns_input(
    inspector: &dyn ned_platform::proc::ProcessInspector,
    leader: u32,
    remote: bool,
    marked: bool,
) -> bool {
    if remote || (marked && ned_platform::RUNNING_ON_WINDOWS) {
        return marked;
    }
    if !marked {
        let argv = inspector.argv(leader).unwrap_or_default();
        let Some((program, args)) = argv.split_first() else {
            return false;
        };
        if !interactive_shell(program, args) {
            return false;
        }
    }
    inspector.foreground_group(leader) == Some(leader)
}

pub(crate) fn draft_ready(vt: &Backend, marked: bool) -> bool {
    if vt.screen() != ned_vt::Screen::Primary {
        return false;
    }
    let cursor = vt.cursor();
    if marked {
        if !vt.cursor_at_prompt() || vt.shell_input() != Some(cursor) {
            return false;
        }
    } else if vt.shell_input().is_some() || vt.last_shell_command().is_some() {
        return false;
    }
    // The cursor can also be at the beginning of a nonempty line.
    blank_from_cursor(vt)
}

/// A blank remainder can still wrap onto a row containing the rest of a draft.
pub(crate) fn blank_from_cursor(vt: &Backend) -> bool {
    let cursor = vt.cursor();
    let mut rest = String::new();
    vt.read_cells(cursor, vt.size().cols, &mut rest).is_ok()
        && rest.trim().is_empty()
        && vt.row_facts(cursor.row).is_ok_and(|facts| !facts.soft_wrapped)
}

/// Only shells and commands get the user's grant for thin-client connections.
fn typed_token(ed: &Editor, kind: &TermKind) -> Result<Option<String>, identity::TokenError> {
    let Some(roles) = matches!(kind, TermKind::Shell | TermKind::Command)
        .then(|| identity::roles(ed))
        .flatten()
    else {
        return Ok(None);
    };
    roles
        .issue_token(Grant {
            class: CallerClass::User,
            session: None,
        })
        .map(Some)
}

/// Revoke the token on startup failure as well as exit.
fn known_to_api(cx: &mut Cx<'_>, id: TermId, job: JobHandle, token: Option<String>) {
    let Some(roles) = identity::roles(cx.editor()) else {
        return;
    };
    cx.spawn(TaskScope::Detached, "terminal.api_role", move |_| {
        Box::pin(async move {
            if let Ok(pid) = job.started().await {
                roles.register_terminal(pid, id);
                job.exited().await;
                roles.forget(pid);
            }
            if let Some(token) = token {
                roles.revoke_token(&token);
            }
        })
    });
}

fn initial_size(cx: &mut Cx<'_>, view: Option<ViewId>) -> TermSize {
    let metrics = match view {
        Some(view) => metrics_of_view(cx, view),
        None => cx.services().metrics.load_full(),
    };
    let ed = cx.editor();
    if let Some(size) = view.and_then(|v| known_size(ed, v)) {
        return size;
    }
    let (cols, rows) = view
        .and_then(|v| body_grid(ed, v, &metrics))
        .unwrap_or(DEFAULT_GRID);
    let (cell_w, cell_h) = view
        .and_then(|v| ned_core::view::ops::text_cell(ed, v, &metrics))
        .unwrap_or((metrics.cell_w, metrics.cell_h));
    TermSize::new(cols, rows, u32::from(cell_w), u32::from(cell_h))
}

fn known_size(ed: &Editor, view: ViewId) -> Option<TermSize> {
    let manager = ed.ext.get::<TerminalManager>()?;
    manager.view_grids.borrow().get(&view).copied()
}

fn body_grid(ed: &Editor, view: ViewId, shared: &MetricsTable) -> Option<(u16, u16)> {
    let (cols, rows) = ned_core::view::ops::body_grid(ed, view, shared)?;
    Some((
        u16::try_from(cols).unwrap_or(u16::MAX),
        u16::try_from(rows).unwrap_or(u16::MAX),
    ))
}

pub(crate) fn note_grid(ed: &mut Editor, b: BufferId, view: ViewId, size: TermSize) {
    if ed.views.get(view).is_none_or(|v| v.buffer != b) {
        return;
    }
    let manager = ed.ext.get_or_default::<TerminalManager>();
    manager.view_grids.get_mut().insert(view, size);
    fit(ed, b, &shown_windows(ed));
}

pub(crate) fn shown_windows(ed: &Editor) -> SmallVec<[(ViewId, BufferId); 8]> {
    ned_core::view::ops::visible_frames(ed)
        .filter_map(|frame| frame.tab())
        .flat_map(|tab| tab.windows())
        .filter_map(|view| Some((view, ed.views.get(view)?.buffer)))
        .collect()
}

/// A view that stops showing terminals can change size without reporting a terminal resize.
pub(crate) fn forget_grids(ed: &Editor) {
    let Some(manager) = ed.ext.get::<TerminalManager>() else {
        return;
    };
    manager.view_grids.borrow_mut().retain(|view, _| {
        ed.views
            .get(*view)
            .is_some_and(|v| manager.entries.contains_key(&v.buffer))
    });
}

/// All views share one PTY size. Prefer the focused window, then the largest grid.
pub(crate) fn fit(ed: &Editor, b: BufferId, shown: &[(ViewId, BufferId)]) {
    let Some(manager) = ed.ext.get::<TerminalManager>() else {
        return;
    };
    let Some(entry) = manager.entries.get(&b) else {
        return;
    };
    let focused = ed.focused_frame().and_then(|f| ed.focused_view(f));
    let grids = manager.view_grids.borrow();
    let area = |size: TermSize| u32::from(size.cols) * u32::from(size.rows);
    let mut chosen: Option<TermSize> = None;
    for (view, _) in shown.iter().filter(|(_, shows)| *shows == b) {
        let Some(&size) = grids.get(view) else {
            continue;
        };
        if Some(*view) == focused {
            chosen = Some(size);
            break;
        }
        if chosen.is_none_or(|c| area(c) < area(size)) {
            chosen = Some(size);
        }
    }
    if let Some(size) = chosen {
        entry.shared.request_size(size);
    }
}

pub(crate) fn shell_spec(name: Arc<str>, cwd: PathBuf, placement: Placement) -> TermSpec {
    TermSpec {
        name,
        kind: TermKind::Shell,
        argv: Vec::new(),
        cwd,
        env: Vec::new(),
        placement,
        state: TermState::Char,
        follow: false,
    }
}

pub(crate) fn default_name(argv: &[OsString]) -> Arc<str> {
    argv.first()
        .map_or_else(|| Arc::from("shell"), |p| Arc::from(program_name(p)))
}

fn activity_line(argv: &[OsString]) -> Option<Arc<str>> {
    let (program, args) = argv.split_first()?;
    let mut line = program_name(program);
    for arg in args {
        line.push(' ');
        line.push_str(&arg.to_string_lossy());
    }
    Some(line.into())
}

pub(crate) fn program_name(path: &OsStr) -> String {
    let name = Path::new(path).file_name().unwrap_or(path).to_string_lossy();
    let suffix = std::env::consts::EXE_SUFFIX;
    let stem = name.len().saturating_sub(suffix.len());
    match name.get(stem..) {
        Some(end) if !suffix.is_empty() && stem > 0 && end.eq_ignore_ascii_case(suffix) => {
            name[..stem].to_owned()
        }
        _ => name.into_owned(),
    }
}

/// Keep all keys on the core while a draft needs review, including keys typed
/// behind the command's input gate which have not reached the terminal queue yet.
pub(crate) fn writing(ed: &Editor, b: BufferId) -> bool {
    entry(ed, b).is_some_and(|e| e.writes > 0 || e.draft.is_some() || e.review_needed())
}

enum DuringWrite {
    Hold,
    Interrupts,
    Answers,
}

impl DuringWrite {
    fn allows(&self, typed: &Typed) -> bool {
        match self {
            Self::Hold => false,
            Self::Answers => true,
            Self::Interrupts => match typed {
                Typed::Key(key) => {
                    matches!(key.logical, Logical::Named(NamedKey::Escape))
                        || matches!(key.text_all_mods.as_deref(), Some("\x1b" | "\x03"))
                        || (key.mods == Mods::CTRL && matches!(&key.logical, Logical::Char(c) if &**c == "c"))
                }
                Typed::Text(text) => matches!(&**text, "\x1b" | "\x03"),
                Typed::Release(_) => true,
            },
        }
    }

    fn passes(&self, input: &TermInput) -> bool {
        match input {
            TermInput::Key(key) => self.allows(&Typed::Key(key.clone())),
            TermInput::Text(text) | TermInput::Paste(text) | TermInput::BracketedPaste(text) => {
                self.allows(&Typed::Text(Arc::clone(text)))
            }
            TermInput::Bytes(_) => matches!(self, Self::Answers),
        }
    }
}

pub(crate) fn holds_typing(ed: &Editor, b: BufferId) -> bool {
    entry(ed, b).is_some_and(|e| e.writes > 0 && !matches!(e.during_write, DuringWrite::Answers))
}

fn submits(key: &KeyInput) -> bool {
    matches!(key.logical, Logical::Named(NamedKey::Enter))
        || key
            .text_all_mods
            .as_deref()
            .is_some_and(|s| s.contains(['\r', '\n']))
        || (key.mods.contains(Mods::CTRL)
            && matches!(&key.logical, Logical::Char(c) if matches!(&**c, "m" | "j" | "M" | "J")))
}

/// A text commit may contain ordinary typing on both sides of a line break.
fn keep_draft(typed: &mut Typed) -> bool {
    match typed {
        Typed::Key(key) => !submits(key),
        Typed::Text(text) => {
            if text.contains(['\r', '\n']) {
                *text = Arc::from(text.replace(['\r', '\n'], ""));
            }
            !text.is_empty()
        }
        Typed::Release(_) => true,
    }
}

pub(crate) fn type_into(ed: &mut Editor, b: BufferId, mut typed: Typed) -> Result<(), CmdError> {
    cancel_draft(ed, b);
    let Some(entry) = entry_mut(ed, b) else {
        return Err(CmdError::user("Terminal is gone"));
    };
    if entry.review_needed() && !keep_draft(&mut typed) {
        return Err(crate::shell_integration::unwritten());
    }
    if entry.writes > 0
        && (!entry.during_write.allows(&typed)
            || matches!(&typed, Typed::Key(key) if key.repeat && key_waits(entry, key.press)))
    {
        entry.held.push_back(Held::Typed(typed));
    } else {
        bypass::deliver(&entry.shared, &typed)
            .map_err(|err| CmdError::user(format!("Terminal input refused: {err}")))?;
    }
    Ok(())
}

/// A repeat in another window does not belong to this program unless it got the press.
fn key_waits(entry: &Entry, press: InputSeq) -> bool {
    entry.held.iter().rev().any(|item| {
        matches!(item, Held::Typed(Typed::Key(key))
            if key.press == press && (!key.repeat || entry.shared.holds_key(press)))
    })
}

/// Only a press or repeat still waiting for this program delays its release. An interrupt or
/// dialog answer can use the same physical key as an older queued tap.
pub(crate) fn release_key(ed: &mut Editor, press: InputSeq) {
    let Some(manager) = ed.ext.get_mut::<TerminalManager>() else {
        return;
    };
    for entry in manager.entries.values_mut() {
        if key_waits(entry, press) {
            entry.held.push_back(Held::Typed(Typed::Release(press)));
            return;
        }
        match entry.shared.send_release(press) {
            Ok(false) => continue,
            Err(ned_proc::JobError::Busy) => {
                entry.held.push_front(Held::Typed(Typed::Release(press)));
                if entry.writes == 0 {
                    retry_held(entry);
                    ed.routing_changed(RouteChange::Transient);
                }
            }
            _ => {}
        }
        return;
    }
}

enum Held {
    Typed(Typed),
    Sequence(oneshot::Sender<Writes>),
}

impl Entry {
    fn review_needed(&self) -> bool {
        self.pending_edit
            .as_ref()
            .is_some_and(|edit| edit.blocks_submission(&self.shared))
    }

    /// Input behind a write has not reached the PTY's typed counter yet.
    pub(crate) fn input_waiting(&self) -> bool {
        self.held
            .iter()
            .any(|item| !matches!(item, Held::Typed(Typed::Release(_))))
    }
}

/// Dropping a cancelled sequence schedules its end on the core.
pub struct Writes {
    // A restart reuses both the buffer and the terminal id, but replaces this record.
    shared: Option<Arc<TerminalShared>>,
}

impl Writes {
    fn new(shared: &Arc<TerminalShared>) -> Self {
        Self {
            shared: Some(Arc::clone(shared)),
        }
    }

    /// Keep typing behind startup context, but let the user interrupt the agent.
    pub fn hold_typing(ed: &mut Editor, b: BufferId) -> Option<Self> {
        entry_mut(ed, b)?.during_write = DuringWrite::Interrupts;
        Self::reserve(ed, b)
    }

    fn reserve(ed: &mut Editor, b: BufferId) -> Option<Self> {
        let entry = entry_mut(ed, b)?;
        entry.writes += 1;
        let writes = Self::new(&entry.shared);
        ed.routing_changed(RouteChange::Transient);
        Some(writes)
    }

    /// While a program needs an answer, only new keys go through to the dialog.
    pub fn answering(&self, ed: &mut Editor, yes: bool) {
        if let Ok(b) = self.buffer(ed)
            && let Some(entry) = entry_mut(ed, b)
        {
            entry.during_write = if yes {
                DuringWrite::Answers
            } else {
                DuringWrite::Interrupts
            };
        }
    }

    /// A failed paste must not submit the question typed behind it.
    /// Return whether a queued submission was withdrawn.
    pub fn leave_draft(&self, ed: &mut Editor) -> bool {
        let mut withdrawn = false;
        if let Ok(b) = self.buffer(ed)
            && let Some(entry) = entry_mut(ed, b)
        {
            entry.held.retain_mut(|input| match input {
                Held::Typed(typed) => {
                    withdrawn |= matches!(typed, Typed::Text(text) if text.contains(['\r', '\n']));
                    let keep = keep_draft(typed);
                    withdrawn |= !keep;
                    keep
                }
                Held::Sequence(_) => true,
            });
        }
        withdrawn
    }

    pub(crate) async fn begin(core: &AsyncCx, b: BufferId) -> Result<Writes, CmdError> {
        core.update(|cx| Self::queue(cx.editor(), b))??.wait(core).await
    }

    /// A write sequence keeps its turn even when no typing is queued.
    pub(crate) fn queue(ed: &mut Editor, b: BufferId) -> Result<Turn, CmdError> {
        let entry = entry_mut(ed, b).ok_or_else(not_terminal)?;
        entry.draft = None;
        if entry.writes > 0 {
            let (ready, wait) = oneshot::channel();
            entry.held.push_back(Held::Sequence(ready));
            return Ok(Turn::Waiting(wait));
        }
        Self::reserve(ed, b).map(Turn::Ready).ok_or_else(not_terminal)
    }

    /// Resolves the destination again after a wait, before taking the clipboard or sending input.
    pub(crate) fn buffer(&self, ed: &Editor) -> Result<BufferId, CmdError> {
        let shared = self.shared.as_ref().ok_or_else(not_terminal)?;
        buffer_of(ed, shared).ok_or(CmdError::Cancelled)
    }

    /// Clipboard and kill-ring pastes belong to the user's input line.
    pub(crate) fn paste(&self, cx: &mut Cx<'_>, text: Arc<str>) -> Result<(), CmdError> {
        let b = self.buffer(cx.editor())?;
        let shared = self.shared.as_ref().ok_or_else(not_terminal)?;
        let before = shared.content_seq();
        send(cx, b, TermInput::Paste(text))?;
        shared.note_user_text(before);
        Ok(())
    }

    pub fn end(mut self, ed: &mut Editor) {
        if let Some(shared) = self.shared.take() {
            end_writes(ed, &shared);
        }
    }
}

impl Drop for Writes {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.take() {
            let core = shared.links.core.clone();
            core.apply("terminal", move |cx| end_writes(cx.editor(), &shared));
        }
    }
}

pub(crate) enum Turn {
    Ready(Writes),
    Waiting(oneshot::Receiver<Writes>),
}

impl Turn {
    async fn wait(self, core: &AsyncCx) -> Result<Writes, CmdError> {
        match self {
            Turn::Ready(writes) => Ok(writes),
            Turn::Waiting(wait) => {
                let token = core
                    .invocation()
                    .map_or_else(CancelToken::never, |inv| inv.cancel);
                let writes = ned_core::command::cancellable(&token, wait)
                    .await?
                    .map_err(|_| CmdError::Cancelled)?;
                core.read(|r| writes.buffer(r.editor()))??;
                Ok(writes)
            }
        }
    }

    pub(crate) fn send<F>(
        self,
        cx: &mut Cx<'_>,
        task: &'static str,
        input: impl FnOnce(AsyncCx) -> F + 'static,
    ) where
        F: Future<Output = Option<TermInput>> + 'static,
    {
        cx.spawn(TaskScope::Detached, task, move |core| {
            Box::pin(async move {
                let sent = async {
                    let writes = self.wait(&core).await?;
                    let Some(input) = input(core.clone()).await else {
                        return Ok(());
                    };
                    core.update(|cx| {
                        let b = writes.buffer(cx.editor())?;
                        let sent = if entry(cx.editor(), b).is_some_and(lifecycle::program_running) {
                            send(cx, b, input)
                        } else {
                            Err(CmdError::Cancelled)
                        };
                        writes.end(cx.editor());
                        sent
                    })?
                };
                if let Err(err) = sent.await
                    && !matches!(err, CmdError::Cancelled)
                {
                    // Reporting can fail if the editor is already borrowed.
                    let _reported = core.update(|cx| cx.editor().report_error(task, &err));
                }
            })
        });
    }
}

/// Stop at the next sequence, leaving the keys after it for its own drain.
fn drain_held(
    held: &mut std::collections::VecDeque<Held>,
    mut deliver: impl FnMut(&Typed) -> Result<(), ned_proc::JobError>,
) -> Result<Option<oneshot::Sender<Writes>>, ned_proc::JobError> {
    while let Some(item) = held.front() {
        if let Held::Typed(typed) = item {
            deliver(typed)?;
        }
        if let Some(Held::Sequence(ready)) = held.pop_front()
            && !ready.is_closed()
        {
            return Ok(Some(ready));
        }
    }
    Ok(None)
}

/// The job has no writable notification. Keep the route fenced until the unsent suffix drains.
fn retry_held(entry: &mut Entry) {
    entry.writes = 1;
    let term = Arc::clone(&entry.shared);
    entry.shared.links.rt.spawn(async move {
        tokio::time::sleep(crate::record::EFFECTS_INTERVAL).await;
        let core = term.links.core.clone();
        core.apply("terminal", move |cx| end_writes(cx.editor(), &term));
    });
}

/// A late cancellation must never release keys queued for a replacement program.
fn end_writes(ed: &mut Editor, shared: &Arc<TerminalShared>) {
    let Some(b) = buffer_of(ed, shared) else {
        return;
    };
    let Some(entry) = entry_mut(ed, b) else {
        return;
    };
    entry.writes = entry.writes.saturating_sub(1);
    if entry.writes == 0 {
        entry.during_write = DuringWrite::Hold;
    }
    if entry.writes == 0 && !entry.held.is_empty() {
        match drain_held(&mut entry.held, |typed| bypass::deliver(shared, typed)) {
            Err(ned_proc::JobError::Busy) if lifecycle::program_running(entry) => {
                retry_held(entry);
                return;
            }
            Err(err) => {
                let lost = entry
                    .held
                    .iter()
                    .filter(|item| matches!(item, Held::Typed(Typed::Key(_) | Typed::Text(_))))
                    .count();
                entry.held.clear();
                if lost > 0 {
                    ed.message(format!("Terminal input refused: {err} ({lost} unsent)"));
                }
            }
            Ok(Some(ready)) => {
                entry.writes = 1;
                // If the waiter leaves before receiving its turn, dropping the
                // reservation schedules the rest of the queue as usual.
                let _ = ready.send(Writes::new(shared));
                return;
            }
            Ok(None) => {}
        }
    }
    ed.routing_changed(RouteChange::Transient);
}

pub fn terminal(ed: &Editor, buffer: BufferId) -> Option<Arc<TerminalShared>> {
    entry(ed, buffer).map(|e| Arc::clone(&e.shared))
}

pub fn title(ed: &Editor, buffer: BufferId) -> Option<Arc<str>> {
    entry(ed, buffer)?.title.clone()
}

pub fn terminals(ed: &Editor) -> Vec<(BufferId, Arc<TerminalShared>)> {
    buffers(ed)
        .iter()
        .filter_map(|&b| Some((b, terminal(ed, b)?)))
        .collect()
}

pub fn state(ed: &Editor, buffer: BufferId) -> Option<TermState> {
    state::of(ed, buffer)
}

pub fn set_state(cx: &mut Cx<'_>, buffer: BufferId, state: TermState) -> Result<(), CmdError> {
    state::set(cx, buffer, state)
}

fn prepare_input(ed: &mut Editor, b: BufferId, input: &TermInput) -> Result<Arc<TerminalShared>, CmdError> {
    let shared = live(ed, b)?;
    if entry(ed, b).is_some_and(Entry::review_needed)
        && match input {
            TermInput::Key(key) => submits(key),
            TermInput::Text(text) | TermInput::Paste(text) => text.contains(['\r', '\n']),
            TermInput::Bytes(bytes) => bytes.contains(&b'\r') || bytes.contains(&b'\n'),
            TermInput::BracketedPaste(_) => false,
        }
    {
        return Err(crate::shell_integration::unwritten());
    }
    cancel_draft(ed, b);
    Ok(shared)
}

/// An automatic tap must still belong to the screen that authorized it when the writer runs.
pub fn tap_if_current(
    ed: &mut Editor,
    buffer: BufferId,
    mut key: KeyInput,
    terminal: &Arc<TerminalShared>,
    seq: u64,
    cancel: &CancelToken,
) -> Result<ned_platform::pty::WriteReceipt, CmdError> {
    if buffer_of(ed, terminal) != Some(buffer) {
        return Err(CmdError::Cancelled);
    }
    key.press = InputSeq::ZERO;
    key.repeat = false;
    prepare_input(ed, buffer, &TermInput::Key(key.clone()))?
        .tap_if_current(&key, seq, cancel.clone())
        .map_err(|err| CmdError::user(format!("{}: {err}", buffer_label(ed, buffer))))?
        .ok_or_else(|| CmdError::user(format!("{}: key was not delivered", buffer_label(ed, buffer))))
}

pub fn send(cx: &mut Cx<'_>, buffer: BufferId, input: TermInput) -> Result<(), CmdError> {
    let ed = cx.editor();
    let shared = prepare_input(ed, buffer, &input)?;
    let changes_line = matches!(&input, TermInput::Text(s) | TermInput::Paste(s) | TermInput::BracketedPaste(s) if !s.is_empty());
    let written = match input {
        TermInput::Text(text) => shared.write_input(text.as_bytes().to_vec()),
        TermInput::Paste(text) => shared.write_input(paste_bytes(&shared, &text, false)?),
        TermInput::BracketedPaste(text) => shared.write_input(paste_bytes(&shared, &text, true)?),
        TermInput::Key(mut key) => {
            key.press = InputSeq::ZERO;
            key.repeat = false;
            match shared.send_input_key(&key, false) {
                Ok(true) => Ok(()),
                Ok(false) => {
                    return Err(CmdError::user(format!(
                        "{}: key was not delivered",
                        buffer_label(ed, buffer)
                    )));
                }
                Err(err) => Err(err),
            }
        }
        TermInput::Bytes(bytes) => shared.write_input(bytes.to_vec()),
    };
    written.map_err(|err| CmdError::user(format!("{}: {err}", buffer_label(ed, buffer))))?;
    if changes_line && let Some(edit) = entry_mut(ed, buffer).and_then(|e| e.pending_edit.as_mut()) {
        edit.superseded = true;
    }
    Ok(())
}

/// Queue independent input so it cannot slip between a command and its Enter.
pub fn send_in_turn(cx: &mut Cx<'_>, buffer: BufferId, input: TermInput) -> Result<(), CmdError> {
    let ed = cx.editor();
    live(ed, buffer)?;
    if entry(ed, buffer).is_none_or(|entry| entry.writes == 0 || entry.during_write.passes(&input)) {
        return send(cx, buffer, input);
    }
    Writes::queue(ed, buffer)?.send(cx, "terminal.send", |_| async move { Some(input) });
    Ok(())
}

fn paste_bytes(shared: &TerminalShared, text: &str, required: bool) -> Result<Vec<u8>, CmdError> {
    let modes = shared.modes().load();
    if required && !modes.bracketed_paste {
        return Err(CmdError::user("The terminal has not enabled bracketed paste"));
    }
    let mut out = Vec::new();
    Backend::encode_paste(&modes, text, &mut out);
    Ok(out)
}

/// Subscriptions belong to the buffer and survive program restarts.
pub fn subscribe(cx: &mut Cx<'_>, buffer: BufferId, listener: TermListener) -> Result<SubId, CmdError> {
    let ed = cx.editor();
    entry(ed, buffer).ok_or_else(not_terminal)?;
    let manager = ed.ext.get_or_default::<TerminalManager>();
    Ok(manager.listeners.insert(Listener { buffer, listener }))
}

pub fn unsubscribe(cx: &mut Cx<'_>, sub: SubId) {
    if let Some(manager) = cx.editor().ext.get_mut::<TerminalManager>() {
        manager.listeners.remove(sub);
    }
}

/// Defer removal on drop so the current event batch can finish.
pub(crate) struct Subscribed {
    core: CoreSender,
    sub: SubId,
}

impl Subscribed {
    pub(crate) fn start(
        cx: &mut Cx<'_>,
        b: BufferId,
        listener: TermListener,
    ) -> Result<Subscribed, CmdError> {
        let sub = subscribe(cx, b, listener)?;
        Ok(Subscribed {
            core: cx.services().core.clone(),
            sub,
        })
    }
}

impl Drop for Subscribed {
    fn drop(&mut self) {
        let sub = self.sub;
        self.core.apply("terminal", move |cx| unsubscribe(cx, sub));
    }
}

pub const AGENT_HINT: &str = "NED_AGENT";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HintedForeground {
    pub job: Foreground,
    pub start_token: Option<u64>,
    /// Start tokens of members that can be targeted independently of the group.
    pub member_tokens: Vec<(u32, u64)>,
    /// The agent named in its leader's environment.
    pub hint: Option<String>,
}

pub async fn foreground(core: &AsyncCx, buffer: BufferId) -> Result<Option<Foreground>, CmdError> {
    Ok(read_foreground(core, buffer, false).await?.map(|fg| fg.job))
}

pub async fn foreground_with_hint(
    core: &AsyncCx,
    buffer: BufferId,
) -> Result<Option<HintedForeground>, CmdError> {
    read_foreground(core, buffer, true).await
}

async fn read_foreground(
    core: &AsyncCx,
    buffer: BufferId,
    hinted: bool,
) -> Result<Option<HintedForeground>, CmdError> {
    let job = core
        .read(|r| live(r.editor(), buffer).map(|shared| shared.job_handle().cloned()))??
        .ok_or_else(not_terminal)?;
    let Ok(leader) = job.started().await else {
        return Ok(None);
    };
    let inspector = Arc::clone(&core.services().inspector);
    let read = core
        .services()
        .cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            let (pid, members) = if hinted {
                inspector.foreground_job(leader)?
            } else {
                let pid = inspector.foreground_group(leader)?;
                (pid, inspector.job_members(leader, pid))
            };
            let start_token = hinted.then(|| inspector.start_token(pid)).flatten();
            let argv = inspector.argv(pid).unwrap_or_default();
            let mut member_tokens = Vec::new();
            let members = members
                .into_iter()
                .map(|member| {
                    let target = ned_platform::proc::job_target(pid, member);
                    if hinted
                        && target != pid
                        && let Some(token) = inspector.start_token(target)
                    {
                        member_tokens.push((target, token));
                    }
                    let argv = if member == pid {
                        argv.clone()
                    } else {
                        inspector.argv(member).unwrap_or_default()
                    };
                    (member, argv, inspector.exe(member))
                })
                .collect();
            let hint = (hinted && pid != leader)
                .then(|| inspector.environ_var(pid, AGENT_HINT))
                .flatten()
                .filter(|value| inspector.environ_var(leader, AGENT_HINT).as_ref() != Some(value))
                .and_then(|value| value.into_string().ok());
            if start_token.is_some() && inspector.start_token(pid) != start_token {
                return None;
            }
            Some(HintedForeground {
                job: Foreground { pid, argv, members },
                start_token,
                member_tokens,
                hint,
            })
        });
    Ok(read.await.unwrap_or_default())
}

pub(crate) fn buffer_of(ed: &Editor, shared: &Arc<TerminalShared>) -> Option<BufferId> {
    let manager = ed.ext.get::<TerminalManager>()?;
    let b = *manager.ids.get(shared.id())?;
    manager
        .entries
        .get(&b)
        .filter(|e| Arc::ptr_eq(&e.shared, shared))
        .map(|_| b)
}

fn drain(cx: &mut Cx<'_>, shared: &Arc<TerminalShared>) {
    let items = shared.take_events(Instant::now());
    let Some(b) = buffer_of(cx.editor(), shared) else {
        return;
    };
    for item in items {
        match item {
            Outgoing::Event(event) => {
                take(cx, b, &event);
                tell(cx, b, &event);
            }
            Outgoing::PlainPrompt => offer_input(cx, b, false),
            Outgoing::Command(number, mut command) => {
                let Some(entry) = entry_mut(cx.editor(), b) else {
                    continue;
                };
                // An end-only shell can still be timed if the foreground probe saw its job start.
                if command.started.is_none()
                    && let Some(previous) = &entry.activity
                    && (matches!(entry.foreground, SampledForeground::Job { .. })
                        || previous.finished == command.finished)
                {
                    command.started = previous.started;
                }
                if number < entry.command_number {
                    continue;
                }
                entry.command_number = number;
                if entry.activity.as_ref() != Some(&command) {
                    let exit = command.finished.and_then(|(_, exit)| exit);
                    entry.activity = Some(command);
                    entry.foreground = SampledForeground::Unseen;
                    // OSC 7 can delay the command's marks.
                    crate::osc133::exit_note(cx.editor(), b, exit);
                    ned_core::buffer::state::state_changed(cx);
                }
            }
            Outgoing::Clipboard(text) => env::clipboard_write(cx, b, &text),
        }
    }
    shared.reschedule();
}

/// Project options follow the terminal's directory, including on a restart.
fn set_directory(ed: &mut Editor, b: BufferId, dir: &Path) -> bool {
    if let Some(buffer) = ed.buffers.get_mut(b)
        && buffer.dir != dir
    {
        dir.clone_into(&mut buffer.dir);
        ned_core::option::store::invalidate(ed);
        return true;
    }
    false
}

/// Refresh idle lists again if the project name arrives after the directory change.
fn directory_changed(cx: &mut Cx<'_>, b: BufferId, dir: &Path) {
    if !set_directory(cx.editor(), b, dir) {
        return;
    }
    ned_core::buffer::state::state_changed(cx);
    let ed = cx.editor();
    if let Some(root) = root::cached_root(ed, dir)
        && root.is_none_or(|r| config::files(ed, &r.dir).is_some())
    {
        return;
    }
    let dir = dir.to_owned();
    cx.spawn(TaskScope::Detached, "terminal.directory", move |core| {
        Box::pin(async move {
            if root::named_project(&core, &dir, false).await.is_some() {
                let _ = core.update(|cx| {
                    if cx.editor().buffers.get(b).is_some_and(|buf| buf.dir == dir) {
                        ned_core::buffer::state::state_changed(cx);
                    }
                });
            }
        })
    });
}

fn take(cx: &mut Cx<'_>, b: BufferId, event: &TermEvent) {
    match event {
        TermEvent::Title(title) => {
            let shown = stripped_title(title);
            let Some(entry) = entry_mut(cx.editor(), b) else {
                return;
            };
            if entry.title.as_deref() == shown.as_deref() {
                return;
            }
            entry.title.clone_from(&shown);
            // The title also appears in the window header.
            crate::state::show(cx.editor(), b);
            let title = shown.map_or(Value::Nil, Value::Str);
            emit(cx, b, "terminal.title_changed", vec![title]);
        }
        TermEvent::Cwd { dir, content_seq } if ned_platform::fs::ssh::is_absolute(dir) => {
            directory_changed(cx, b, dir);
            if entry_mut(cx.editor(), b).is_some_and(|entry| entry.confirmed_cd(dir, *content_seq)) {
                cx.editor().message_literal(crate::api::moved_to(dir));
            }
            let dir = Value::Str(Arc::from(dir.to_string_lossy()));
            emit(cx, b, "terminal.cwd_changed", vec![dir]);
        }
        TermEvent::Exited(info) => lifecycle::exited(cx, b, *info),
        TermEvent::Notification { title, body } => env::notification(cx, b, title, body),
        TermEvent::Bell => emit(cx, b, "terminal.bell", Vec::new()),
        TermEvent::Prompt(mark) => {
            if let Some(entry) = entry_mut(cx.editor(), b) {
                entry.marked = true;
                // An end can carry a status without a block. A delayed start must
                // leave even its own command's result alone.
                let status = match mark.kind {
                    PromptKind::CommandEnd { exit } if mark.command >= entry.command_number => Some(exit),
                    PromptKind::OutputStart if mark.command > entry.command_number => Some(None),
                    _ => None,
                };
                if let Some(exit) = status {
                    entry.command_number = mark.command;
                    crate::osc133::exit_note(cx.editor(), b, exit);
                }
            }
            if mark.kind == PromptKind::CommandStart {
                offer_input(cx, b, true);
            }
            match mark.kind {
                PromptKind::CommandEnd { exit } => {
                    let code = exit.map_or(Value::Nil, |code| Value::Int(i64::from(code)));
                    emit(cx, b, "terminal.command_done", vec![code]);
                }
                kind => {
                    let name = match kind {
                        PromptKind::PromptStart => "prompt",
                        PromptKind::CommandStart => "input",
                        _ => "output",
                    };
                    emit(cx, b, "terminal.prompt", vec![Value::Str(Arc::from(name))]);
                }
            }
        }
        TermEvent::Output { .. } => state::output(cx.editor(), b),
        TermEvent::Cwd { .. } | TermEvent::Progress(_) => {}
    }
}

/// The glyphs agents animate at the start of their titles while they work (Claude Code's activity
/// glyphs; Braille spinners are U+2800–U+28FF), after herdr's `stripped_terminal_title` (Apache-2.0).
const ACTIVITY_GLYPHS: &str = "·✢✳✶✻✽◐◓◑◒";

/// Strip a standalone leading spinner so its frames count as one title.
fn stripped_title(title: &str) -> Option<Arc<str>> {
    let title = title.trim();
    let mut chars = title.chars();
    let first = chars.next()?;
    let rest = chars.as_str();
    let spinner = matches!(first, '\u{2800}'..='\u{28ff}') || ACTIVITY_GLYPHS.contains(first);
    let stripped = if spinner && rest.chars().next().is_none_or(char::is_whitespace) {
        rest.trim_start()
    } else {
        title
    };
    (!stripped.is_empty()).then(|| Arc::from(stripped))
}

fn emit(cx: &mut Cx<'_>, b: BufferId, name: &str, args: Vec<Value>) {
    cx.emit(EventKind::Feature(Arc::from(name)), Some(b), args);
}

fn tell(cx: &mut Cx<'_>, b: BufferId, event: &TermEvent) {
    let listeners: Vec<TermListener> = cx
        .editor()
        .ext
        .get::<TerminalManager>()
        .map(|m| {
            m.listeners
                .values()
                .filter(|l| l.buffer == b)
                .map(|l| Rc::clone(&l.listener))
                .collect()
        })
        .unwrap_or_default();
    for listener in listeners {
        listener(cx, b, event);
    }
}

/// Close on exit regardless of `terminal.kill_buffer_on_exit`. If trust is pending,
/// cancel startup even if the project is later approved.
pub fn end(ed: &mut Editor, b: BufferId) -> bool {
    let waits = |m: &TerminalManager| m.starting.contains_key(&b);
    if ed.ext.get::<TerminalManager>().is_some_and(waits) {
        ed.kill_buffer(b);
        return true;
    }
    let Some(entry) = entry_mut(ed, b) else {
        return false;
    };
    if entry.exit.is_some() {
        ed.kill_buffer(b);
        return true;
    }
    entry.draft = None;
    entry.closing = true;
    if let Some(job) = entry.shared.job_handle() {
        job.terminate();
    }
    true
}

fn forget(ed: &mut Editor, b: BufferId) {
    placement::forget(ed, b);
    let manager = ed.ext.get_or_default::<TerminalManager>();
    if let Some((id, _)) = manager.starting.remove(&b) {
        manager.ids.remove(id);
    }
    if let Some(entry) = manager.entries.remove(&b) {
        manager.ids.remove(entry.id);
        if let Some(job) = entry.shared.job_handle() {
            job.terminate();
        }
    }
    manager.order.retain(|&o| o != b);
    manager.listeners.retain(|_, l| l.buffer != b);
    env::forget(ed, b);
}

fn killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        forget(cx.editor(), *b);
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(TerminalManager::default());
    crate::text::on_terminals(reg, EventKind::BufferKilled, true, killed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pipeline_with_one_surviving_program_uses_its_profile() {
        let mut fg = Foreground {
            pid: 12,
            argv: vec!["seq".into()],
            members: vec![(13, vec!["/usr/bin/vim".into(), "-".into()], None)],
        };
        assert_eq!(program_name(&fg.program_argv()[0]), "seq");
        fg.argv.clear();
        assert_eq!(program_name(&fg.program_argv()[0]), "vim");
        fg.members.push((14, vec!["cat".into()], None));
        assert!(fg.program_argv().is_empty());
    }

    #[test]
    fn an_unconfirmed_edit_keeps_typing_but_cannot_be_submitted() {
        for key in KeyInput::spec("RET C-m C-j") {
            assert!(!keep_draft(&mut Typed::Key(key)));
        }
        let mut text = Typed::Text(Arc::from("a\r\nb"));
        assert!(keep_draft(&mut text));
        assert!(matches!(text, Typed::Text(text) if &*text == "ab"));
        assert!(!keep_draft(&mut Typed::Text(Arc::from("\n"))));
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn live_distinguishes_a_cmd_child_from_a_worker_at_the_prompt() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let term = crate::record::tests::terminal(rt.handle().clone(), TermWaker::inert());
        let cmd = OsStr::new("cmd.exe");
        term.with_backend(|vt| {
            let mut effects = ned_vt::Effects::default();
            let prompt = b"\x1b]133;D\x07\x1b]133;A\x07C:\\>\x1b]133;B\x07";
            vt.feed(prompt, &mut effects);
            vt.feed(b"ping -n 10 127.0.0.1", &mut effects);
            assert!(shell_has_prompt(vt, cmd));
            vt.feed(b"\r\nreply", &mut effects);
            assert!(!shell_has_prompt(vt, cmd));
            vt.feed(prompt, &mut effects);
            assert!(shell_has_prompt(vt, cmd));
        });
    }

    #[test]
    fn a_parked_frame_supplies_no_terminal_grid() {
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_core::server::{self, Frontend};

        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        h.update(|cx| {
            let first = server::current(cx.editor()).unwrap();
            let old = cx.editor().focused_view(first).unwrap();
            let buffer = cx.editor().views[old].buffer;
            server::park(cx, first);
            let second = server::open_new_frame(cx, Frontend::Gui, Some(buffer)).unwrap();
            let ed = cx.editor();
            let live = ed.focused_view(second).unwrap();
            assert_eq!(&shown_windows(ed)[..], &[(live, buffer)]);
        });
    }

    #[test]
    fn closing_a_terminal_waiting_for_trust_releases_its_id_and_startup_waiters() {
        use ned_app::headless::{Harness, HarnessOpts};
        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let b = ed.buffers.by_name("scratch").expect("scratch");
            let manager = ed.ext.get_or_default::<TerminalManager>();
            let id = manager.ids.insert(b);
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            manager.starting.insert(b, (id, vec![tx]));
            forget(ed, b);
            let manager = ed.ext.get::<TerminalManager>().expect("manager");
            assert!(!manager.ids.contains_key(id));
            assert!(!manager.starting.contains_key(&b));
            assert!(matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ));
        });
    }

    #[test]
    fn giving_up_the_wait_for_trust_holds_the_commands_input_again() {
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_core::command::def::{CommandDef, Handler};
        use ned_core::registry::OwnerClass;
        use ned_core::runtime::GateState;

        thread_local! {
            static STATES: RefCell<Vec<Option<GateState>>> = RefCell::default();
        }
        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("test");
            let run = Handler::Async(|core, inv, _| {
                Box::pin(async move {
                    let note = || {
                        let state = core.update(|cx| cx.gate().state(inv.id))?;
                        STATES.with(|s| s.borrow_mut().push(state));
                        Ok::<_, CmdError>(())
                    };
                    let b = core.update(|cx| {
                        let ed = cx.editor();
                        let b = ed.buffers.by_name("scratch").expect("scratch");
                        let manager = ed.ext.get_or_default::<TerminalManager>();
                        let id = manager.ids.insert(b);
                        manager.starting.insert(b, (id, Vec::new()));
                        b
                    })?;
                    let mut wait = Box::pin(started(&core, b));
                    assert!(futures_util::poll!(&mut wait).is_pending());
                    note()?;
                    drop(wait);
                    note()
                })
            });
            Registrar::new(ed, unit, OwnerClass::User)
                .command(CommandDef::anywhere("test.give_up", "Gives the wait up.", run))
                .expect("registered");
        });
        h.keys("M-x");
        h.type_text("test.give_up");
        h.keys("RET");
        let states = STATES.with(|s| s.borrow().clone());
        assert_eq!(states, [Some(GateState::Prompting(1)), Some(GateState::Held)]);
    }

    #[cfg(feature = "ghostty")]
    #[expect(clippy::disallowed_methods, reason = "the test drives its own job runtime")]
    #[test]
    fn a_full_queue_keeps_the_release_until_the_job_accepts_it() {
        use ned_display::route::HeldKeys;
        use ned_display::{InputEvent, TermHandle, TermSource};
        use ned_platform::pty::INPUT_QUEUE;
        use ned_proc::{
            Capture, ChildContext, Collector, EnvPolicy, JobError, JobIo, JobSpec, Jobs, KillPolicy, Owner,
            Session,
        };
        use ned_vt::{KittyFlags, VtInputModes};
        use tokio_util::bytes::Bytes;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let jobs = Jobs::start(rt.handle().clone(), Arc::new(EnvPolicy::from_process())).unwrap();
        let term = crate::record::tests::terminal(rt.handle().clone(), TermWaker::inert());
        term.modes().publish(VtInputModes {
            kitty: KittyFlags::DISAMBIGUATE | KittyFlags::REPORT_EVENTS,
            ..VtInputModes::default()
        });
        let spec = JobSpec {
            program: ned_platform::test_tools::posix_tool("cat"),
            args: Vec::new(),
            cwd: std::env::current_dir().unwrap(),
            context: ChildContext::Term,
            extra_env: Vec::new(),
            io: JobIo::Pipes {
                stdin: true,
                stdout: Capture::Collect { limit: 4096 },
                stderr: Capture::Discard,
            },
            input: None,
            label: "key recorder".into(),
            session: Session::Group,
            owner: Owner::Editor,
            kill: KillPolicy::immediate(),
            cancel: CancelToken::detached(),
            query_on_exit: false,
        };
        let output = Collector::new(&spec.io);
        let job = jobs.spawn(spec, output.sink());
        let guard = job.terminate_on_drop();
        term.attach(job.clone());
        // The reader cannot start until block_on. Leave exactly one slot for the press.
        let fill = Bytes::from_static(b".");
        for _ in 0..INPUT_QUEUE - 2 {
            job.write(fill.clone()).unwrap();
        }
        let space = job.write_confirmed(fill).unwrap();
        let mut key = KeyInput::spec("a").remove(0);
        let press = InputSeq(1);
        let route: TermHandle = term.clone();
        let mut keys = HeldKeys::default();
        assert!(keys.dispatch(press, &mut key, Some(&route)));
        let typed = term.typed_at();
        assert!(term.with_backend(|vt| term.take_pending_input(vt)));
        assert_eq!(keys.key_up(&key.code), Some(InputEvent::KeyUp { press }));
        let mut held = std::collections::VecDeque::from([Held::Typed(Typed::Release(press))]);
        let send = |key: &Typed| bypass::deliver(&term, key);
        assert!(matches!(drain_held(&mut held, send), Err(JobError::Busy)));
        assert!(term.holds_key(press));
        assert_eq!(held.len(), 1);

        rt.block_on(space).unwrap();
        assert!(drain_held(&mut held, send).unwrap().is_none());
        assert!(!term.holds_key(press));
        assert!(!term.release_key(press), "a duplicate release does nothing");
        assert_eq!(term.typed_at(), typed);
        assert!(!term.with_backend(|vt| term.take_pending_input(vt)));
        job.close_stdin();
        let bytes = output.finish(rt.block_on(job.exited())).stdout;
        guard.disarm();
        assert_eq!(&bytes[INPUT_QUEUE - 1..], b"a\x1b[97;1:3u");
    }

    #[test]
    fn a_full_queue_preserves_the_unsent_suffix() {
        let keys = ["a", "b", "c"].map(|s| Typed::Text(Arc::from(s)));
        let mut held = std::collections::VecDeque::from(keys.clone().map(Held::Typed));
        let result = drain_held(&mut held, |key| {
            if key == &keys[0] {
                Ok(())
            } else {
                Err(ned_proc::JobError::Busy)
            }
        });
        assert!(matches!(result, Err(ned_proc::JobError::Busy)));
        let (paste, _wait) = oneshot::channel();
        held.push_back(Held::Sequence(paste));
        held.push_back(Held::Typed(Typed::Text(Arc::from("after"))));
        let mut sent = Vec::new();
        let next = drain_held(&mut held, |key| {
            sent.push(key.clone());
            Ok(())
        })
        .unwrap();
        assert!(next.is_some(), "the paste can start now");
        assert_eq!(sent, keys[1..]);
        assert!(matches!(held.front(), Some(Held::Typed(Typed::Text(s))) if &**s == "after"));
    }
}
