// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Terminal commands, prompt checks and output capture. A write sequence keeps typing
//! behind the command while it waits for a prompt or for a paste to settle.

use std::cmp::Reverse;
use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Prio, ViewId};
use ned_core::buffer::BufferSpec;
use ned_core::buffer::name::Related;
use ned_core::command::StaticPlace;
use ned_core::command::args::{ArgSpec, ArgValue, Args, SourceSpec, cancellable};
use ned_core::command::invocation::{Invocation, Prefix};
use ned_core::edit::prepared::{self, PASTE_ON_POOL, prepare_on_pool};
use ned_core::files::{save, visit};
use ned_core::option::opt;
use ned_core::project::root::find_root;
use ned_core::prompt::{self, Asker};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::ShellKind;
use ned_core::value::Value;
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{AsyncCx, Buffer, CmdError, CmdResult, CommandDef, Cx, Editor, Handler};
use ned_display::{KeyInput, TermState};
use ned_platform::path::{Style, native_in};
use ned_text::{ChangeSet, PreparedChange, SelectionSet, Text};
use ned_vt::{GridRefId, PAGE_ROWS, ScreenPoint, TerminalBackend};
use regex::Regex;
use tokio::sync::Notify;

use crate::external::{self, EXTERNAL_TARGET, Outside};
use crate::manager::{
    self, Foreground, Placement, Subscribed, TermInput, TermKind, TermListener, TermSpec, Writes,
};
use crate::record::{TermEvent, TerminalShared};
use crate::remote::REMOTE_CLIENTS;
use crate::span::{self, Hold, Span};
use crate::state::{CHAR, COPY};
use crate::text::clamp_row;
use crate::{lifecycle, osc133, placement, pty_handler, shell_integration};

ned_core::declare_options! {
    /// Choose the terminal that `\[terminal.send_region]`, `\[terminal.cd]`, `\[terminal.insert_screen]`,
    /// `\[terminal.insert_history]`, `\[terminal.dir]` and `ned.terminal.target()` act on.
    /// Leave empty to use a running terminal in this tab, then the most recently typed in. While an agent
    /// you started runs there, sending and changing directory use another shell that waits at its prompt,
    /// or start one. If another shell does not report its prompt, they say that the terminal is busy.
    /// If none is available, sending, changing directory and inserting start a shell. To use the
    /// project's `dev` terminal, set `ned.opt.terminal.default_target = "dev"` in `init.lua`.
    /// The name is the one given at launch. Renaming the buffer keeps its destination.
    pub DEFAULT_TARGET: Arc<str> = "terminal.default_target", default Arc::from(""), scopes GLOBAL | PROJECT;
}

const CAPTURE_KIND: &str = "capture";

const DEV: &str = "dev";

/// Some programs treat Enter in the same read as part of the paste.
const ENTER_DELAY: Duration = Duration::from_millis(30);

pub(crate) const RECENT_LINES: u32 = 80;

const STARTUP_WAIT: Duration = Duration::from_secs(5);

/// How long to wait for the shell to start a new input line after interrupting a draft.
const PROMPT_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    Read,
    Prompt,
}

fn candidates(ed: &Editor) -> impl Iterator<Item = BufferId> + '_ {
    manager::buffers(ed).iter().copied().filter(|&b| {
        manager::entry(ed, b)
            .is_some_and(|e| lifecycle::program_running(e) && !matches!(e.spec.kind, TermKind::Agent(_)))
    })
}

/// Includes agents started by the user inside an interactive shell.
fn agent_runs(ed: &Editor, b: BufferId) -> bool {
    ed.buffers
        .get(b)
        .is_some_and(|buffer| &*buffer.props.kind == ned_core::buffer::kind::AGENT)
}

fn named_target(ed: &Editor, view: ViewId) -> Option<Arc<str>> {
    let b = ed.views.get(view).map(|v| v.buffer).unwrap_or_default();
    Some(opt(ed, DEFAULT_TARGET, b, view)).filter(|name| !name.is_empty())
}

fn runs_shell(ed: &Editor, b: BufferId) -> bool {
    manager::launch_spec(ed, b).is_some_and(|spec| spec.program_kind() == TermKind::Shell)
}

pub(crate) fn target(ed: &Editor, view: ViewId) -> Option<BufferId> {
    if let Some(named) = named_target(ed, view) {
        let target = manager::destination(ed, &ned_core::view::buffer_dir(ed, view), &named)?;
        return candidates(ed).find(|&b| b == target);
    }
    preferred(ed, view).first().copied()
}

fn preferred(ed: &Editor, view: ViewId) -> Vec<BufferId> {
    let tab =
        ned_core::view::ops::locate(ed, view).and_then(|loc| ed.frames.get(loc.frame)?.tabs.get(loc.tab));
    let windows = tab.map(|tab| {
        let mut windows = tab.windows();
        // The popup slot first.
        windows.rotate_right(usize::from(tab.side.is_some()));
        windows
    });
    let shown: Vec<BufferId> = windows
        .into_iter()
        .flatten()
        .filter_map(|v| Some(ed.views.get(v)?.buffer))
        .collect();
    let mut found: Vec<BufferId> = candidates(ed).collect();
    // The newest comes first among those never typed into.
    found.reverse();
    found.sort_by_key(|&b| {
        let place = shown.iter().position(|&s| s == b).unwrap_or(shown.len());
        let typed = manager::entry(ed, b).map_or(0, |e| e.shared.typed_at());
        (place, Reverse(typed))
    });
    found
}

/// Only redirect an unnamed target occupied by an agent. If another shell's status is
/// unknown, keep the busy target so the command fails instead of starting a new shell.
async fn running_target(
    core: &AsyncCx,
    view: ViewId,
    need: Need,
) -> Result<Option<(BufferId, Evidence)>, CmdError> {
    let (as_found, others) = core.read(|r| {
        let ed = r.editor();
        let found = target(ed, view);
        let implicit = need == Need::Prompt && named_target(ed, view).is_none();
        let taken = implicit && found.is_some_and(|b| agent_runs(ed, b));
        let others = taken.then(|| {
            let mut others = preferred(ed, view);
            others.retain(|&b| runs_shell(ed, b) && !agent_runs(ed, b));
            others
        });
        let as_found = found.map(|b| {
            let evidence = if !implicit {
                Evidence::NotBusy
            } else if runs_shell(ed, b) {
                Evidence::Shell
            } else {
                Evidence::Waiting
            };
            (b, evidence)
        });
        (as_found, others)
    })?;
    let Some(others) = others else {
        return Ok(as_found);
    };
    let mut untold = false;
    for b in others {
        match prompt_state(core, b).await {
            Ok(state) if state.waits() => return Ok(Some((b, Evidence::Waiting))),
            Ok(PromptState {
                activity: ShellActivity::Busy(_) | ShellActivity::Unconfirmed(Some(_)),
                ..
            }) => {}
            _ => untold = true,
        }
    }
    Ok(as_found.filter(|_| untold))
}

async fn start_target(
    core: &AsyncCx,
    view: ViewId,
    dir: &Path,
    named: Option<Arc<str>>,
    need: Need,
) -> Result<(BufferId, Evidence), CmdError> {
    let root = find_root(core, dir)
        .await?
        .map_or_else(|| dir.to_path_buf(), |root| root.dir);
    if let Some(running) = running_target(core, view, need).await? {
        return Ok(running);
    }
    let evidence = if named.is_some() {
        Evidence::NotBusy
    } else {
        Evidence::Shell
    };
    let b = if let Some(name) = &named
        && let Some(saved) = core.read(|r| manager::destination(r.editor(), dir, name))?
    {
        ned_core::session::restore::materialize(core, saved).await?
    } else {
        let name = named.unwrap_or_else(|| Arc::from(DEV));
        let spec = manager::shell_spec(name, root, Placement::Popup);
        // The first shell of a session loads the integration scripts only once they are written.
        shell_integration::scripts_ready(core).await;
        core.update(|cx| manager::spawn_shown(cx, spec, |cx, b| placement::show_unselected(cx, view, b)))??
    };
    drawn(core, b).await?;
    Ok((b, evidence))
}

fn watch_output(cx: &mut Cx<'_>, b: BufferId) -> Result<(Subscribed, Rc<Notify>), CmdError> {
    let output = Rc::new(Notify::new());
    let woken = Rc::clone(&output);
    let listener: TermListener = Rc::new(move |_, _, event| {
        if matches!(
            event,
            TermEvent::Output { .. } | TermEvent::Prompt(_) | TermEvent::Exited(_)
        ) {
            woken.notify_one();
        }
    });
    let listening = Subscribed::start(cx, b, listener)?;
    Ok((listening, output))
}

/// Resizes and a pseudoconsole's opening clear advance the output sequence even on a blank grid.
async fn drawn(core: &AsyncCx, b: BufferId) -> CmdResult {
    manager::started(core, b).await?;
    let (_listening, output) = core.update(|cx| watch_output(cx, b))??;
    let shared = core
        .read(|r| manager::terminal(r.editor(), b))?
        .ok_or_else(manager::not_terminal)?;
    let wait = async {
        while !shared.exited() {
            if shared.content_seq() != 0 {
                let screen = Arc::clone(&shared);
                if osc133::off_core(core, move || {
                    screen.with_backend(|vt| crate::record::screen_has_text(vt))
                })
                .await?
                {
                    break;
                }
            }
            output.notified().await;
        }
        Ok(())
    };
    // A program that draws nothing in time is used all the same.
    tokio::time::timeout(STARTUP_WAIT, wait).await.unwrap_or(Ok(()))
}

enum Target {
    Ned(BufferId, Evidence),
    External(Outside),
}

async fn ask_target(
    core: &AsyncCx,
    inv: &Invocation,
    terminals: Vec<BufferId>,
    external: Option<Outside>,
) -> Result<Target, CmdError> {
    let mut rows = Vec::with_capacity(terminals.len());
    for b in terminals {
        let dir = core.read(|r| dir_of(r.editor(), b))?;
        let program = manager::foreground(core, b)
            .await
            .ok()
            .flatten()
            .and_then(|fg| fg.argv.first().map(|p| manager::program_name(p)));
        let detail = match program {
            Some(program) => format!("{program}  {}", dir.display()),
            None => dir.display().to_string(),
        };
        rows.push((b, Arc::from(detail)));
    }
    let spec = ArgSpec::Choose {
        prompt: Arc::from("Terminal: "),
        source: SourceSpec::Buffers {
            rows: rows.into(),
            other: external.as_ref().map(|_| Arc::from(EXTERNAL_TARGET)),
        },
    };
    match (prompt::ask(core, Asker::of(inv), &spec, None).await?, external) {
        (ArgValue::Buffer(b), _) => Ok(Target::Ned(b, Evidence::NotBusy)),
        (ArgValue::Text(name), Some(external)) if &*name == EXTERNAL_TARGET => Ok(Target::External(external)),
        _ => Err(CmdError::Cancelled),
    }
}

async fn chosen_target(core: &AsyncCx, inv: &Invocation, dir: &Path, need: Need) -> Result<Target, CmdError> {
    if let Some(target) = chosen(core, inv).await? {
        return Ok(target);
    }
    if let Some((b, evidence)) = running_target(core, inv.view, need).await? {
        return Ok(Target::Ned(b, evidence));
    }
    let named = core.read(|r| named_target(r.editor(), inv.view))?;
    let quit = core.interrupt_key();
    let notice: Arc<str> = format!("Starting terminal ({quit} to cancel)").into();
    let activity = RunningActivity::begin_with_notice(core, "terminal.start", notice)?;
    let (b, evidence) = activity
        .wait(inv, start_target(core, inv.view, dir, named, need))
        .await??;
    Ok(Target::Ned(b, evidence))
}

async fn chosen(core: &AsyncCx, inv: &Invocation) -> Result<Option<Target>, CmdError> {
    let (configured, outside) = core.read(|r| {
        let ed = r.editor();
        (
            external::configured(ed, inv.view),
            external::targeted(ed, inv.view),
        )
    })?;
    if matches!(inv.prefix, Prefix::Universal(_)) {
        let terminals = core.read(|r| candidates(r.editor()).collect::<Vec<_>>())?;
        return ask_target(core, inv, terminals, configured).await.map(Some);
    }
    if outside {
        return configured
            .map(|outside| Some(Target::External(outside)))
            .ok_or_else(|| {
                CmdError::user("terminal.target is external, but terminal.external names no program")
            });
    }
    Ok(None)
}

pub(crate) fn moved_to(dir: &Path) -> String {
    format!("Terminal directory -> '{}'", dir.display())
}

struct PromptState {
    activity: ShellActivity,
    has_input: bool,
    /// Text after the cursor may be a right prompt rather than input.
    text_follows: bool,
    line: InputLine,
}

/// The cursor can rule out writing to cmd but cannot identify a foreground job for a kill.
#[derive(PartialEq, Eq)]
enum InputLine {
    /// First row of the input line while the cursor is still on it, including soft wraps.
    Waiting(u32),
    CmdOutput,
    Unknown,
}

impl PromptState {
    /// Read the prompt and the input we might clear together, after the foreground check.
    fn read(
        vt: &ned_vt::Backend,
        kind: Option<ShellKind>,
        marked: bool,
        local: Option<(u32, Option<Foreground>)>,
        inferred: bool,
    ) -> Self {
        let input = vt.shell_input();
        let line = if let Some(start) = osc133::waiting_input(vt) {
            InputLine::Waiting(start.row)
        } else if kind == Some(ShellKind::Cmd) && input.is_some() {
            // cmd has no output mark. Its first input mark can still be waiting behind
            // OSC 7 when a builtin has already left the prompt's logical line.
            InputLine::CmdOutput
        } else {
            InputLine::Unknown
        };
        let at_prompt = if inferred {
            manager::at_input_prompt(vt)
        } else {
            vt.cursor_at_prompt()
        };
        let activity = match local {
            Some((leader, job)) => shell_activity(leader, job.as_ref(), marked, at_prompt, inferred),
            // The local foreground is the transport. Only the remote shell's marks can tell.
            None if at_prompt => ShellActivity::AtPrompt,
            None if marked => ShellActivity::Busy(A_COMMAND.to_owned()),
            None => ShellActivity::Unconfirmed(None),
        };
        let input = input.filter(|_| !matches!(activity, ShellActivity::Replacement(_)));
        Self {
            activity,
            has_input: input.is_some_and(|start| vt.cursor() > start),
            text_follows: input == Some(vt.cursor()) && !manager::blank_from_cursor(vt),
            line,
        }
    }

    fn waits(&self) -> bool {
        matches!(self.activity, ShellActivity::AtPrompt) && matches!(self.line, InputLine::Waiting(_))
    }

    fn refusal(&self, evidence: Evidence, name: &str) -> Option<String> {
        match &self.activity {
            ShellActivity::Busy(program) => Some(busy(name, program)),
            ShellActivity::Replacement(program) | ShellActivity::Unconfirmed(Some(program))
                if evidence != Evidence::NotBusy =>
            {
                Some(busy(name, program))
            }
            _ if self.line == InputLine::CmdOutput => Some(busy(name, A_COMMAND)),
            // A continuation keeps the input mark but has left the first logical line.
            _ if self.line == InputLine::Unknown && self.has_input => Some(NO_PROMPT.to_owned()),
            _ if evidence == Evidence::NotBusy => None,
            _ if evidence == Evidence::Shell => None,
            ShellActivity::AtPrompt if evidence == Evidence::Prompt || self.waits() => None,
            _ => Some(NO_PROMPT.to_owned()),
        }
    }
}

pub(crate) enum ShellActivity {
    AtPrompt,
    /// An exec can leave the shell's input mark on a replacement program.
    Replacement(String),
    /// A pseudoconsole descendant can be a background job. Ask before killing it.
    InferredChild(String),
    Busy(String),
    Unconfirmed(Option<String>),
    /// A local foreground read failed. It cannot establish that killing the shell is safe.
    Unavailable,
}

const A_COMMAND: &str = "a command";

fn busy(name: &str, program: &str) -> String {
    format!("Terminal {name} is busy ({program})")
}

const NO_PROMPT: &str = "The shell has not reported a prompt";

fn unreadable() -> CmdError {
    CmdError::user("The terminal could not be read")
}

async fn prompt_state(core: &AsyncCx, b: BufferId) -> Result<PromptState, CmdError> {
    with_prompt(core, b, |_, state| Ok(state)).await
}

/// Keep the screen stable from the prompt check through the first write. Wait behind
/// a resize off the core so a send and its subscription still share one core turn.
async fn with_prompt<T>(
    core: &AsyncCx,
    b: BufferId,
    use_prompt: impl FnOnce(&mut Cx<'_>, PromptState) -> Result<T, CmdError>,
) -> Result<T, CmdError> {
    let (shared, agent, remote) = core.read(|r| {
        let ed = r.editor();
        let shared = manager::live(ed, b)?;
        let entry = manager::entry(ed, b).ok_or_else(manager::not_terminal)?;
        let agent = match &entry.spec.kind {
            TermKind::Agent(name) => Some(name.to_string()),
            _ if ned_platform::RUNNING_ON_WINDOWS && !entry.marked && agent_runs(ed, b) => {
                Some("an agent".to_owned())
            }
            _ => None,
        };
        let remote = ned_platform::fs::ssh::is_remote(&entry.launch.cwd);
        Ok::<_, CmdError>((shared, agent, remote))
    })??;
    if let Some(agent) = agent {
        let state = PromptState {
            activity: ShellActivity::Busy(agent),
            has_input: false,
            text_follows: false,
            line: InputLine::Unknown,
        };
        return core.update(|cx| use_prompt(cx, state))?;
    }
    let local = if remote {
        None
    } else {
        let job = shared.job_handle().ok_or_else(unreadable)?;
        let leader = job
            .started()
            .await
            .map_err(|err| CmdError::user(err.to_string()))?;
        Some((leader, manager::foreground(core, b).await?))
    };
    loop {
        if let Some(vt) = shared.engine().try_lock() {
            return core.update(|cx| {
                let ed = cx.editor();
                if manager::buffer_of(ed, &shared) != Some(b) {
                    return Err(CmdError::Cancelled);
                }
                let entry = manager::entry(ed, b).ok_or_else(manager::not_terminal)?;
                let marked = entry.marked;
                let kind = shell_kind(ed, b);
                let mut state = PromptState::read(&vt, kind, marked, local, ned_platform::RUNNING_ON_WINDOWS);
                // A foreground shell can still be editing a draft or waiting in a builtin.
                if state.line == InputLine::Unknown
                    && !marked
                    && entry.spec.program_kind() == TermKind::Shell
                    && shared.outstanding_input(&vt)
                {
                    state.has_input = true;
                }
                let result = use_prompt(cx, state);
                drop(vt);
                result
            })?;
        }
        let waiting = Arc::clone(&shared);
        osc133::off_core(core, move || drop(waiting.engine().lock())).await?;
    }
}

fn shell_activity(
    leader: u32,
    job: Option<&Foreground>,
    marked: bool,
    at_prompt: bool,
    inferred: bool,
) -> ShellActivity {
    // A pseudoconsole has no foreground group. Its newest descendant can be
    // a background worker, even after the shell has returned to its prompt.
    if inferred && at_prompt {
        return ShellActivity::AtPrompt;
    }
    let child = job.filter(|fg| fg.pid != leader);
    if inferred && !marked && child.is_some() {
        return ShellActivity::InferredChild(busy_name(child));
    }
    if child.is_some() || (marked && !at_prompt) {
        return ShellActivity::Busy(busy_name(child));
    }
    if at_prompt {
        if job.is_some_and(Foreground::is_program) {
            return ShellActivity::Replacement(busy_name(job));
        }
        return ShellActivity::AtPrompt;
    }
    let Some(fg) = job else {
        return ShellActivity::Unavailable;
    };
    if fg.is_program() {
        return ShellActivity::Unconfirmed(Some(busy_name(job)));
    }
    // The Windows inspector already skipped launchers that forward to Git Bash or WSL.
    if inferred || fg.argv.is_empty() {
        return ShellActivity::Unconfirmed(None);
    }
    // Without job control the shell's command runs in the shell's own group.
    for (pid, argv, exe) in &fg.members {
        if *pid != leader
            && let Some(name) = argv
                .first()
                .map(OsString::as_os_str)
                .or_else(|| exe.as_deref().map(Path::as_os_str))
        {
            return ShellActivity::Busy(manager::program_name(name));
        }
    }
    // Even a shell on its own may be in a builtin such as `read`.
    ShellActivity::Unconfirmed(None)
}

fn busy_name(job: Option<&Foreground>) -> String {
    job.and_then(|job| {
        job.argv.first().map(OsString::as_os_str).or_else(|| {
            job.members
                .iter()
                .find(|(pid, _, _)| *pid == job.pid)?
                .2
                .as_deref()
                .map(Path::as_os_str)
        })
    })
    .map_or_else(|| String::from(A_COMMAND), manager::program_name)
}

pub(crate) async fn foreground_activity(core: &AsyncCx, b: BufferId) -> Result<ShellActivity, CmdError> {
    Ok(prompt_state(core, b).await?.activity)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Evidence {
    /// An explicitly chosen terminal need not be a shell.
    NotBusy,
    /// An implicitly chosen shell may lack prompt marks, but may have replaced itself with a program.
    Shell,
    /// A shortcut requires a reported shell prompt.
    Prompt,
    /// A substitute shell must still be waiting for input.
    Waiting,
}

enum Submit<'a> {
    Run,
    Cd(&'a Path),
    Paste,
}

enum PromptWrite {
    Report,
    Interrupted(InterruptedDraft),
    Sent(u64),
}

struct InterruptedDraft {
    draft_row: u32,
    before: u64,
    _listening: Subscribed,
    output: Rc<Notify>,
}

impl InterruptedDraft {
    /// A queued event can belong to the old prompt. Compare the parser's input
    /// marks, or the input rows for shells that omit OSC 133 B.
    async fn send_at_next_prompt(
        self,
        core: &AsyncCx,
        b: BufferId,
        shared: &TerminalShared,
        cancel: &CancelToken,
        write: impl Fn(&mut Cx<'_>) -> Result<u64, CmdError>,
    ) -> Result<u64, CmdError> {
        let wait = async {
            loop {
                self.output.notified().await;
                if self.before != 0 && shared.input_mark() <= self.before && !shared.exited() {
                    continue;
                }
                let sent = with_prompt(core, b, |cx, state| {
                    let fresh = shared.input_mark() > self.before
                        || (self.before == 0 && state.line != InputLine::Waiting(self.draft_row));
                    if fresh && state.waits() && !state.has_input {
                        return write(cx).map(Some);
                    }
                    Ok(None)
                })
                .await?;
                if let Some(number) = sent {
                    return Ok(number);
                }
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(CmdError::Cancelled),
            () = shared.closed.cancelled() => Err(CmdError::Cancelled),
            () = tokio::time::sleep(PROMPT_WAIT) => {
                let name = core.read(|r| manager::buffer_label(r.editor(), b))?;
                Err(CmdError::user(busy(&name, A_COMMAND)))
            }
            result = wait => result,
        }
    }
}

impl PromptWrite {
    /// Subscribe before sending C-c so even an immediate redraw wakes the writer.
    fn interrupt_draft(
        cx: &mut Cx<'_>,
        b: BufferId,
        shared: &TerminalShared,
        draft_row: u32,
    ) -> Result<Self, CmdError> {
        let (listening, output) = watch_output(cx, b)?;
        let before = shared.input_mark();
        let c_c = KeyInput::spec("C-c").remove(0);
        manager::send(cx, b, TermInput::Key(c_c))?;
        Ok(Self::Interrupted(InterruptedDraft {
            draft_row,
            before,
            _listening: listening,
            output,
        }))
    }

    /// After C-c the shell can still take bytes for the old line. Wait for a fresh prompt.
    async fn send(
        core: &AsyncCx,
        writes: Writes,
        evidence: Evidence,
        line: Result<String, CmdError>,
        submission: Submit<'_>,
        cancel: &CancelToken,
    ) -> Result<(Arc<TerminalShared>, u64), CmdError> {
        let b = core.read(|r| writes.buffer(r.editor()))??;
        let shared = core.read(|r| manager::live(r.editor(), b))??;
        let paste = matches!(submission, Submit::Paste);
        let input = line.map(|line| {
            if paste {
                TermInput::Paste(Arc::from(line))
            } else {
                TermInput::Text(Arc::from(format!("{line}\r")))
            }
        });
        let write = |cx: &mut Cx<'_>| {
            cancel.check()?;
            writes.buffer(cx.editor())?;
            // An interrupt can itself end a command. Read its number only at the final write.
            let number = shared.command_number() + 1;
            manager::send(cx, b, input.clone()?)?;
            if let (Submit::Cd(dir), Ok(TermInput::Text(line))) = (&submission, &input)
                && let Some(entry) = manager::entry_mut(cx.editor(), b)
            {
                // OSC 7 validation can still be holding the first prompt event.
                if entry.marked || shared.input_mark() != 0 {
                    entry.sent_cd(number, line, dir);
                } else {
                    cx.editor()
                        .message_literal(format!("Terminal directory request sent for '{}'", dir.display()));
                }
            }
            Ok::<_, CmdError>(number)
        };
        let mut reported_draft = None;
        let number = loop {
            let check = with_prompt(core, b, |cx, state| {
                cancel.check()?;
                writes.buffer(cx.editor())?;
                if let Some(refusal) = state.refusal(evidence, &manager::buffer_label(cx.editor(), b)) {
                    return Err(CmdError::user(refusal));
                }
                // A failed directory lookup must not interrupt a draft.
                input.as_ref().map_err(Clone::clone)?;
                if state.text_follows && reported_draft.is_none() {
                    return Ok(Self::Report);
                }
                if let InputLine::Waiting(row) = state.line
                    && (state.has_input || reported_draft == Some(true))
                {
                    return Self::interrupt_draft(cx, b, &shared, row);
                }
                write(cx).map(Self::Sent)
            });
            match cancellable(cancel, check).await?? {
                Self::Sent(number) => break number,
                Self::Report => {
                    // A right prompt can look like a draft. Ask outside the engine lock.
                    let report = cancellable(cancel, shell_integration::report(core, b)).await??;
                    reported_draft = Some(!matches!(report, Some(reported) if reported.line().is_empty()));
                }
                Self::Interrupted(pending) => {
                    break pending
                        .send_at_next_prompt(core, b, &shared, cancel, write)
                        .await?;
                }
            }
        };
        if paste {
            tokio::time::sleep(ENTER_DELAY).await;
            core.update(|cx| {
                let b = writes.buffer(cx.editor())?;
                manager::send(cx, b, TermInput::Text(Arc::from("\r")))
            })??;
        }
        core.update(|cx| writes.end(cx.editor()))?;
        Ok((shared, number))
    }
}

/// Keep the program handle and command number so a wait can outlive the buffer.
pub(crate) async fn run_command(
    core: &AsyncCx,
    b: BufferId,
    command: &str,
    cwd: Option<&Path>,
    clear: bool,
    cancel: &CancelToken,
) -> Result<(Arc<TerminalShared>, u64), CmdError> {
    cancel.check()?;
    let writes = cancellable(cancel, Writes::begin(core, b)).await??;
    let (kind, _) = prompt_shell(core, b, cancel).await?;
    let line = command_line(kind, command, cwd, clear);
    PromptWrite::send(core, writes, Evidence::NotBusy, Ok(line), Submit::Run, cancel).await
}

/// A failed directory change must skip the whole command, including any later pipelines.
pub fn command_line(kind: ShellKind, command: &str, cwd: Option<&Path>, clear: bool) -> String {
    let steps = |line: &str, sep: &str| {
        if clear {
            format!("{}{sep}{line}", clear_command(kind))
        } else {
            line.to_owned()
        }
    };
    let Some(dir) = cwd else {
        return steps(command, separator(kind));
    };
    let cd = cd_line(kind, dir);
    let several = command.contains([';', '&', '|', '\n', '\r']);
    match kind {
        ShellKind::PowerShell | ShellKind::Pwsh if several || kind == ShellKind::PowerShell => {
            format!("{cd}; if ($?) {{ {} }}", steps(command, "; "))
        }
        ShellKind::Nu => format!("do --env {{ {cd}; {} }}", steps(command, "; ")),
        _ => {
            let line = match kind {
                ShellKind::Posix | ShellKind::Fish if several => format!("eval {}", kind.quote(command)),
                ShellKind::Cmd if several => format!("({command})"),
                _ => command.to_owned(),
            };
            format!("{cd} && {}", steps(&line, " && "))
        }
    }
}

/// The host chooses the shell when the connection opens.
pub(crate) fn shell_kind(ed: &Editor, b: BufferId) -> Option<ShellKind> {
    with_shell_program(ed, b, ShellKind::of)
}

pub(crate) fn with_shell_program<R>(ed: &Editor, b: BufferId, f: impl FnOnce(&OsStr) -> R) -> Option<R> {
    let entry = manager::entry(ed, b)?;
    let program = if ned_platform::fs::ssh::is_remote(&entry.launch.cwd) {
        entry.shared.job_handle()?.remote_program()?
    } else {
        &entry.launch.program
    };
    Some(f(program))
}

/// Wait for the host's shell choice. Quoting for the wrong shell can turn part of a path into a command.
pub(crate) async fn prompt_shell(
    core: &AsyncCx,
    b: BufferId,
    cancel: &CancelToken,
) -> Result<(ShellKind, PathBuf), CmdError> {
    let read = || {
        core.read(|r| {
            let ed = r.editor();
            let entry = manager::entry(ed, b).ok_or_else(manager::not_terminal)?;
            let job = entry.shared.job_handle().cloned();
            Ok::<_, CmdError>((shell_kind(ed, b), entry.launch.cwd.clone(), job))
        })?
    };
    let (kind, dir, job) = read()?;
    if let Some(kind) = kind {
        return Ok((kind, dir));
    }
    let job = job.ok_or_else(unreadable)?;
    let _activity = RunningActivity::begin(core, "terminal.connect", "Waiting for the host's shell".into())?;
    cancellable(cancel, job.started())
        .await?
        .map_err(|err| CmdError::user(err.to_string()))?;
    let (kind, dir, _) = read()?;
    // Without a kind the terminal was started again meanwhile, and the line was not meant for that shell.
    Ok((kind.ok_or(CmdError::Cancelled)?, dir))
}

/// ned stores Windows paths with `/`. cmd and Windows PowerShell need native `\` separators.
fn cd_line(kind: ShellKind, dir: &Path) -> String {
    let shown = dir.to_string_lossy();
    let dir = match kind {
        ShellKind::Cmd | ShellKind::PowerShell => native_in(&shown, Style::Windows),
        ShellKind::Pwsh => native_in(&shown, Style::HOST),
        _ => shown,
    };
    match kind {
        ShellKind::PowerShell | ShellKind::Pwsh => format!("Set-Location -LiteralPath {}", kind.quote(&dir)),
        // cmd cannot make a UNC path its directory: pushd maps the share to a drive.
        ShellKind::Cmd if dir.starts_with(r"\\") => format!("pushd {}", kind.quote(&dir)),
        ShellKind::Cmd => format!("cd /d {}", kind.quote(&dir)),
        _ => format!("cd {}", kind.quote(&dir)),
    }
}

fn clear_command(kind: ShellKind) -> &'static str {
    match kind {
        // Move the screen into history. A shell's clear can also erase scrollback (3J).
        ShellKind::Posix | ShellKind::Fish => r#"printf "\033[H\033[22J\033[2J""#,
        ShellKind::PowerShell | ShellKind::Pwsh => "Clear-Host",
        ShellKind::Cmd => "cls",
        ShellKind::Nu => "clear",
    }
}

/// Windows PowerShell 5.1 lacks `&&`. Guard directory changes separately with `$?`.
fn separator(kind: ShellKind) -> &'static str {
    match kind {
        ShellKind::PowerShell => "; ",
        _ => " && ",
    }
}

/// cmd has no string evaluation and a `)` in the text can end a block early. Check the directory
/// first because cmd runs subsequent lines even if `cd` fails.
fn send_line(kind: ShellKind, dir: &Path, text: &str) -> String {
    let cd = cd_line(kind, dir);
    match kind {
        ShellKind::PowerShell => format!(
            "{cd}; if ($?) {{ Invoke-Expression {} }}",
            kind.quote(&format!("Clear-Host\n{text}\n"))
        ),
        ShellKind::Pwsh => format!(
            "{cd} && Invoke-Expression {}",
            kind.quote(&format!("Clear-Host\n{text}\n"))
        ),
        ShellKind::Cmd => std::iter::once(format!("{cd} && cls"))
            .chain(
                text.lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(str::to_owned),
            )
            .collect::<Vec<_>>()
            .join("\r"),
        _ => format!(
            "{cd} && eval {}",
            kind.quote(&format!("{}\n{text}\n", clear_command(kind)))
        ),
    }
}

async fn shell_destination(
    core: &AsyncCx,
    b: BufferId,
    dir: &Path,
    cancel: &CancelToken,
) -> Result<(ShellKind, PathBuf), CmdError> {
    let (kind, start_dir) = prompt_shell(core, b, cancel).await?;
    if let Some(shell) = core.read(|r| manager::entry(r.editor(), b)?.launch.direct_wsl())? {
        let _activity = RunningActivity::begin(core, "terminal.wsl", "Resolving the WSL directory".into())?;
        return cancellable(cancel, async {
            let distro = match shell.distro {
                Some(name) => name,
                None => ned_platform::remote::wsl::session_default()
                    .await
                    .ok_or_else(|| CmdError::user("The default WSL distribution is unknown"))?,
            };
            let user = shell.user.map_or_else(String::new, |user| format!("{user}@"));
            let guest = PathBuf::from(format!("/wsl:{user}{distro}:~"));
            if ned_platform::remote::wsl::distro_of(&guest).as_ref() != Some(&distro) {
                return Err(CmdError::user("The WSL distribution is unavailable"));
            }
            crate::remote::shell_directory(kind, &guest, dir).await
        })
        .await?;
    }
    crate::remote::shell_directory(kind, &start_dir, dir).await
}

pub(crate) async fn cd(
    core: &AsyncCx,
    b: BufferId,
    dir: &Path,
    evidence: Evidence,
    cancel: &CancelToken,
) -> CmdResult {
    cancel.check()?;
    let writes = cancellable(cancel, Writes::begin(core, b)).await??;
    // A shell that is not known yet has shown no prompt either.
    if matches!(evidence, Evidence::Prompt | Evidence::Waiting)
        && core.read(|r| shell_kind(r.editor(), b))?.is_none()
    {
        return Err(CmdError::user(NO_PROMPT));
    }
    let destination = cancellable(cancel, shell_destination(core, b, dir, cancel)).await?;
    let line = destination.map(|(kind, path)| cd_line(kind, &path));
    PromptWrite::send(core, writes, evidence, line, Submit::Cd(dir), cancel).await?;
    Ok(())
}

pub(crate) fn dir_of(ed: &Editor, b: BufferId) -> PathBuf {
    ed.buffers
        .get(b)
        .map(|buffer| buffer.dir.clone())
        .unwrap_or_default()
}

fn send_region(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let region = match args.0.first() {
            Some(ArgValue::Region(range)) => Some(range.clone()),
            _ => None,
        };
        let dir = core
            .read(|r| inv.directory(r.editor()))?
            .ok_or(CmdError::Cancelled)?;
        let text = crate::copy::selection_text(&core, inv.buffer, inv.view, region, &inv.cancel).await?;
        let text = text.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            return Err(CmdError::user("Nothing to send"));
        }
        let target = chosen_target(&core, &inv, &dir, Need::Prompt).await?;
        let name = match target {
            Target::Ned(b, evidence) => {
                let writes = Writes::begin(&core, b).await?;
                let (kind, path) = shell_destination(&core, b, &dir, &inv.cancel).await?;
                if kind == ShellKind::Cmd
                    && !core
                        .services()
                        .vfs
                        .stat(&dir)
                        .await
                        .is_ok_and(|stat| stat.kind == ned_platform::fs::FileKind::Dir)
                {
                    return Err(CmdError::user(format!("{} is not a directory", dir.display())));
                }
                let line = send_line(kind, &path, text);
                PromptWrite::send(&core, writes, evidence, Ok(line), Submit::Paste, &inv.cancel).await?;
                core.update(|cx| {
                    placement::show_unselected(cx, inv.view, b);
                    manager::buffer_label(cx.editor(), b)
                })?
            }
            Target::External(outside) => {
                crate::remote::typeable(&dir)?;
                // Assume POSIX syntax because ned cannot inspect the external shell.
                let line = send_line(ShellKind::Posix, &dir, text);
                external::send(&core, &outside, &dir, line, &inv.cancel).await?;
                Arc::from(EXTERNAL_TARGET)
            }
        };
        core.update(|cx| {
            cx.editor()
                .message_literal(manager::sent_message(text.lines().count(), &name));
        })?;
        Ok(())
    })
}

fn cd_command(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let dir = match args.0.first() {
            Some(ArgValue::Path(dir)) => dir.clone(),
            Some(ArgValue::Text(dir)) => PathBuf::from(&**dir),
            _ => return Err(CmdError::user("terminal.cd needs a directory")),
        };
        if let Some(ArgValue::Buffer(buffer)) = args.get(1) {
            // A picker's shortcut from that terminal: only at its shell's prompt.
            return cd(&core, *buffer, &dir, Evidence::Prompt, &inv.cancel).await;
        }
        let origin = core
            .read(|r| inv.directory(r.editor()))?
            .ok_or(CmdError::Cancelled)?;
        match chosen_target(&core, &inv, &origin, Need::Prompt).await? {
            Target::Ned(b, evidence) => {
                cd(&core, b, &dir, evidence, &inv.cancel).await?;
                core.update(|cx| {
                    placement::show_unselected(cx, inv.view, b);
                })?;
                Ok(())
            }
            Target::External(outside) => {
                external::cd(&core, &outside, &origin, &dir, &inv.cancel).await?;
                core.update(|cx| cx.editor().message(moved_to(&dir)))?;
                Ok(())
            }
        }
    })
}

async fn terminal_dir(core: &AsyncCx, b: BufferId) -> Result<PathBuf, CmdError> {
    let program = manager::foreground(core, b)
        .await?
        .and_then(|fg| fg.argv.first().map(|p| manager::program_name(p)));
    if let Some(program) = program.filter(|p| REMOTE_CLIENTS.contains(&p.as_str())) {
        let name = core.read(|r| manager::buffer_label(r.editor(), b))?;
        return Err(CmdError::user(format!(
            "Terminal {name} runs {program}: its directory is on another host"
        )));
    }
    Ok(core.read(|r| dir_of(r.editor(), b))?)
}

fn list_terminal_dir(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let origin = core
            .read(|r| inv.directory(r.editor()))?
            .ok_or(CmdError::Cancelled)?;
        let target = match chosen(&core, &inv).await? {
            Some(target) => target,
            None => core
                .read(|r| target(r.editor(), inv.view))?
                .map(|b| Target::Ned(b, Evidence::NotBusy))
                .ok_or_else(|| CmdError::user("No terminal runs"))?,
        };
        let dir = match target {
            Target::Ned(b, _) => terminal_dir(&core, b).await?,
            Target::External(outside) => external::directory(&core, &outside, &origin, &inv.cancel).await?,
        };
        let listing = visit::dir_listing(&core, &dir, &inv.cancel)
            .await?
            .ok_or_else(|| CmdError::user(format!("No directory {}", dir.display())))?;
        core.update(|cx| cx.editor().show_buffer(inv.view, listing))?;
        Ok(())
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Visible,
    Recent {
        lines: u32,
        /// Other scopes join soft wraps.
        unwrapped: bool,
    },
    /// OSC 133 C to D.
    LastOutput,
    /// OSC 133 B to D, including the command line.
    LastCommand,
    All,
}

impl Scope {
    pub(crate) fn named(name: &str, lines: Option<u32>) -> Option<Scope> {
        let lines = lines.unwrap_or(RECENT_LINES);
        Some(match name {
            "visible" => Scope::Visible,
            "recent" => Scope::Recent {
                lines,
                unwrapped: false,
            },
            "recent-unwrapped" => Scope::Recent {
                lines,
                unwrapped: true,
            },
            "last-output" => Scope::LastOutput,
            "all" => Scope::All,
            _ => return None,
        })
    }

    fn first_row(self, total: u64, screen: u64) -> u64 {
        match self {
            Scope::Visible => total.saturating_sub(screen),
            Scope::Recent { lines, .. } => total.saturating_sub(u64::from(lines)),
            Scope::LastOutput | Scope::LastCommand | Scope::All => 0,
        }
    }
}

fn viewport_rows(viewport: ned_vt::Scrollbar) -> Range<u32> {
    clamp_row(viewport.offset)..clamp_row(viewport.offset.saturating_add(viewport.len).min(viewport.total))
}

/// Read up to one page and return the next row. A short read must still make progress.
pub(crate) fn checked_page(
    rows: Range<u32>,
    page: impl FnOnce(Range<u32>) -> Result<u32, ned_vt::VtError>,
) -> Result<u32, CmdError> {
    let row = rows.start;
    let to = rows.end.min(row.saturating_add(PAGE_ROWS));
    let count =
        page(row..to).map_err(|err| CmdError::user(format!("Cannot capture terminal row {row}: {err}")))?;
    if count == 0 || count > to - row {
        return Err(CmdError::user(format!(
            "Terminal history changed at row {row} of {}",
            rows.end
        )));
    }
    Ok(row + count)
}

/// Hold the engine lock throughout or verify that rows have not moved between pages.
pub(crate) fn read_range(
    rows: Range<u32>,
    cancel: &CancelToken,
    mut page: impl FnMut(Range<u32>, &mut String) -> Result<u32, ned_vt::VtError>,
) -> Result<String, CmdError> {
    let mut out = String::new();
    let mut row = rows.start;
    while row < rows.end {
        cancel.check()?;
        row = checked_page(row..rows.end, |rows| page(rows, &mut out))?;
    }
    cancel.check()?;
    Ok(out)
}

pub(crate) fn read_rows(
    engine: &impl Hold,
    scope: Scope,
    number: Option<u64>,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    span::read(engine, cancel, |vt| scope_span(vt, scope, number)).map(trim_rows)
}

fn trim_rows(text: Option<String>) -> String {
    let mut text = text.unwrap_or_default();
    let kept = text.trim_end_matches(['\n', ' ']).len();
    text.truncate(kept);
    text
}

fn scope_span(vt: &ned_vt::Backend, scope: Scope, number: Option<u64>) -> Option<Span> {
    let viewport = vt.scrollbar();
    let end = clamp_row(viewport.total);
    let whole = |rows, unwrap| Span {
        rows,
        cells: None,
        unwrap,
    };
    Some(match scope {
        Scope::LastOutput | Scope::LastCommand => {
            let block = match number {
                Some(n) => vt.numbered_command(n)?,
                None => vt.command_block(None)?,
            };
            let cells = command_range(&block, scope)?;
            Span {
                rows: cell_rows(&cells),
                cells: Some(cells),
                unwrap: true,
            }
        }
        Scope::Visible => whole(viewport_rows(viewport), true),
        Scope::Recent { lines, unwrapped } => whole(
            clamp_row(viewport.total.saturating_sub(u64::from(lines)))..end,
            unwrapped,
        ),
        Scope::All => whole(0..end, true),
    })
}

async fn capture_shown(
    core: &AsyncCx,
    b: BufferId,
    scope: Scope,
    place: Place,
    cancel: &CancelToken,
) -> Result<(BufferId, usize), CmdError> {
    let work = async {
        let text = capture(core, b, scope, cancel).await?;
        put_text(core, place, text, cancel).await
    };
    if scope != Scope::All {
        return work.await;
    }
    let _activity = ned_core::redisplay::modeline::running(core, "terminal.capture", "Capture")?;
    core.update(|cx| {
        cx.editor()
            .message("Reading terminal history… \\[keyboard.quit_dwim] stops the capture")
    })?;
    let result = work.await?;
    cancel.check()?;
    core.update(|cx| cx.editor().message("Terminal history captured"))?;
    Ok(result)
}

pub async fn capture(
    core: &AsyncCx,
    b: BufferId,
    scope: Scope,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    let shared = core
        .read(|r| manager::terminal(r.editor(), b))?
        .ok_or_else(manager::not_terminal)?;
    capture_record(core, shared, scope, None, cancel).await
}

pub(crate) async fn marked_output(
    core: &AsyncCx,
    b: BufferId,
    scope: Scope,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    let shared = core
        .read(|r| manager::terminal(r.editor(), b))?
        .ok_or_else(manager::not_terminal)?;
    capture_with(core, shared, cancel, move |shared, cancel| {
        let rows = span::read(shared, cancel, |vt| scope_span(vt, scope, None))?
            .ok_or_else(|| CmdError::user("No command output: the shell marks none (OSC 133)"))?;
        let text = trim_rows(Some(rows));
        if text.is_empty() {
            return Err(CmdError::user("This command produced no output"));
        }
        Ok(text)
    })
    .await
}

/// A program without shell marks has a single output stream. Its exit notice belongs to ned.
pub async fn capture_output(core: &AsyncCx, b: BufferId, cancel: &CancelToken) -> Result<String, CmdError> {
    let (shared, marked) = core
        .read(|r| manager::entry(r.editor(), b).map(|e| (Arc::clone(&e.shared), e.marked)))?
        .ok_or_else(manager::not_terminal)?;
    if marked {
        return capture_record(core, shared, Scope::LastOutput, None, cancel).await;
    }
    capture_with(core, shared, cancel, |shared, cancel| {
        read_program_output(shared, shared, cancel)
    })
    .await
}

fn read_program_output(
    engine: &impl Hold,
    shared: &TerminalShared,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    span::read_until(
        engine,
        cancel,
        |vt| scope_span(vt, Scope::All, None),
        |vt| shared.footer_row(vt),
    )
    .map(trim_rows)
}

pub(crate) async fn capture_record(
    core: &AsyncCx,
    shared: Arc<TerminalShared>,
    scope: Scope,
    number: Option<u64>,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    capture_with(core, shared, cancel, move |shared, cancel| {
        read_rows(shared, scope, number, cancel)
    })
    .await
}

/// Resolve point and read both ends under one lock. A pruned prefix would turn the
/// remainder of a wrapped line into a different command.
pub(crate) async fn capture_line(
    core: &AsyncCx,
    shared: Arc<TerminalShared>,
    seq: u64,
    (pin, line_break): (GridRefId, bool),
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    capture_with(core, shared, cancel, move |shared, cancel| {
        shared.with_backend(|vt| {
            // A pin can survive a rewrite of the command or its wraps in place.
            if shared.content_seq() != seq {
                return Err(CmdError::Cancelled);
            }
            let mut row = vt.resolve(pin).ok_or(CmdError::Cancelled)?.row;
            if line_break {
                row = row.checked_add(1).ok_or_else(unreadable)?;
                if u64::from(row) >= vt.scrollbar().total {
                    return Ok(String::new());
                }
            }
            let facts = |row| vt.row_facts(row).map_err(|_| unreadable());
            let (mut first, mut last) = (row, row);
            while facts(first)?.wrap_continuation {
                cancel.check()?;
                first = first.checked_sub(1).ok_or_else(unreadable)?;
            }
            while facts(last)?.soft_wrapped {
                cancel.check()?;
                last = last.checked_add(1).ok_or_else(unreadable)?;
            }
            let end = last.checked_add(1).ok_or_else(unreadable)?;
            let mut line = read_range(first..end, cancel, |rows, out| {
                vt.read_plain_rows(rows, true, out)
            })?;
            line.truncate(line.trim_end_matches('\n').len());
            Ok(line)
        })
    })
    .await
}

async fn capture_with(
    core: &AsyncCx,
    shared: Arc<TerminalShared>,
    cancel: &CancelToken,
    capture: impl FnOnce(&Arc<TerminalShared>, &CancelToken) -> Result<String, CmdError> + Send + 'static,
) -> Result<String, CmdError> {
    let read = core.services().cpu.run(Prio::Io, cancel.clone(), move |cancel| {
        let text = capture(&shared, cancel);
        pty_handler::after_reads(&shared);
        text
    });
    read.await?
}

fn command_range(block: &ned_vt::CommandBlock, scope: Scope) -> Option<Range<ScreenPoint>> {
    let start = if scope == Scope::LastCommand {
        block.input?
    } else {
        block.output.start
    };
    Some(start..block.output.end)
}

pub(crate) fn cell_rows(cells: &Range<ScreenPoint>) -> Range<u32> {
    let end = cells.end.row.saturating_add(u32::from(cells.end.col > 0));
    if cells.is_empty() {
        end..end
    } else {
        cells.start.row..end
    }
}

/// One page of an unwrapped, half-open cell range. A partial row takes its
/// own turn so the ordinary page reader can join wraps between the endpoints.
pub(crate) fn read_cells(
    vt: &ned_vt::Backend,
    cells: &Range<ScreenPoint>,
    rows: Range<u32>,
    out: &mut String,
) -> Result<u32, ned_vt::VtError> {
    let row = rows.start;
    let col = if row == cells.start.row {
        cells.start.col
    } else {
        0
    };
    if row == cells.end.row {
        vt.read_cells(ScreenPoint { row, col }, cells.end.col, out)?;
        out.push('\n');
        return Ok(1);
    }
    if col > 0 {
        vt.read_cells(ScreenPoint { row, col }, vt.size().cols, out)?;
        if !vt.row_facts(row)?.soft_wrapped {
            out.push('\n');
        }
        return Ok(1);
    }
    vt.read_plain_rows(row..rows.end.min(cells.end.row), true, out)
}

fn screen_top(vt: &ned_vt::Backend) -> u32 {
    clamp_row(vt.scrollbar().total.saturating_sub(u64::from(vt.size().rows)))
}

/// Match unwrapped lines. Track the live screen through pruning so each pass rechecks
/// only lines the program can still change.
pub(crate) struct OutputScan {
    shared: Arc<TerminalShared>,
    pattern: Regex,
    source: Scope,
    /// Where the last step's live screen began, or its command output ended when that was above it.
    resume: Option<GridRefId>,
    /// A new command can reuse the previous one's rows after a clear.
    command: Option<std::time::Instant>,
}

impl OutputScan {
    pub(crate) fn new(shared: Arc<TerminalShared>, pattern: Regex, source: Scope) -> OutputScan {
        OutputScan {
            shared,
            pattern,
            source,
            resume: None,
            command: None,
        }
    }

    /// Resume at the first mutable line. A recent scan's tracked position
    /// never backs up into text excluded by its initial limit.
    fn rows(&mut self) -> Range<ScreenPoint> {
        let (source, previous) = (self.source, self.resume.take());
        let (cells, resume) = self.shared.with_backend(|vt| {
            let resumed = previous.and_then(|id| {
                let at = vt.resolve(id);
                vt.untrack(id);
                at
            });
            let left = |row| ScreenPoint { row, col: 0 };
            let line_start = |mut row, floor: ScreenPoint| {
                while row > floor.row && vt.row_facts(row).is_ok_and(|f| f.wrap_continuation) {
                    row -= 1;
                }
                left(row).max(floor)
            };
            if matches!(source, Scope::LastOutput | Scope::LastCommand) {
                let Some(block) = vt.command_block(None) else {
                    return (left(0)..left(0), None);
                };
                let Some(mut cells) = command_range(&block, source) else {
                    return (left(0)..left(0), None);
                };
                let command = block
                    .command
                    .started
                    .or_else(|| block.command.finished.map(|(at, _)| at));
                if self.command == command
                    && let Some(at) = resumed
                {
                    cells.start = line_start(at.row.min(cells.end.row), cells.start);
                }
                self.command = command;
                let resume = block.output.end.row.min(screen_top(vt));
                return (cells, vt.track(left(resume)).ok());
            }
            let total = vt.scrollbar().total;
            let screen = u64::from(vt.size().rows);
            let top = screen_top(vt);
            let first = left(clamp_row(source.first_row(total, screen)));
            let (from, next) = if matches!(source, Scope::Recent { .. }) {
                // A partly filled screen can print new text above the last N
                // rows. Back up to the cursor only across unused space.
                let from = if previous.is_some() {
                    resumed.unwrap_or_default()
                } else {
                    first
                };
                let floor = if previous.is_none() && vt.cursor() < from {
                    let gap = vt.cursor()..from;
                    let blank = read_range(cell_rows(&gap), &CancelToken::never(), |page, out| {
                        read_cells(vt, &gap, page, out)
                    })
                    .is_ok_and(|s| s.trim_matches([' ', '\n']).is_empty());
                    if blank { gap.start } else { from }
                } else {
                    from
                };
                (from, line_start(top, floor))
            } else {
                (resumed.map_or(first, |at| line_start(at.row, first)), left(top))
            };
            (from..left(clamp_row(total)), vt.track(next).ok())
        });
        self.resume = resume;
        cells
    }

    /// Run off the core because the engine lock can block.
    pub(crate) fn step(&mut self) -> bool {
        let cells = self.rows();
        let rows = cell_rows(&cells);
        let mut lines = String::new();
        let mut row = rows.start;
        let mut found = false;
        while row < rows.end && !found {
            let to = rows.end.min(row.saturating_add(PAGE_ROWS));
            match self
                .shared
                .with_backend(|vt| read_cells(vt, &cells, row..to, &mut lines))
            {
                Ok(read) if read > 0 => row += read,
                _ => break,
            }
            // A page can split a soft-wrapped line. Keep its unfinished tail for the next page.
            if let Some(end) = lines.rfind('\n') {
                found = lines[..=end].lines().any(|line| self.pattern.is_match(line));
                lines.drain(..=end);
            }
        }
        pty_handler::after_reads(&self.shared);
        found || (!lines.is_empty() && self.pattern.is_match(&lines))
    }
}

impl Drop for OutputScan {
    fn drop(&mut self) {
        if let Some(id) = self.resume.take() {
            self.shared.release(id);
        }
    }
}

pub(crate) async fn scan_step(core: &AsyncCx, mut scan: OutputScan) -> Result<(bool, OutputScan), CmdError> {
    core.services()
        .cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            let found = scan.step();
            (found, scan)
        })
        .await
        .map_err(|_| unreadable())
}

#[derive(Clone, Copy, Debug)]
enum Place {
    Point {
        buffer: BufferId,
        view: ViewId,
        at: usize,
        version: ned_base::Version,
        selection: (u64, u64),
    },
    Capture(BufferId),
}

fn can_replace_capture(buffer: &Buffer) -> bool {
    buffer.file.is_none() && !save::save_in_progress(buffer)
}

fn resolve_place(
    ed: &mut Editor,
    place: Place,
    prepared_for: Option<BufferId>,
) -> Option<(BufferId, Range<usize>)> {
    match place {
        Place::Point {
            buffer,
            view,
            at,
            version,
            selection,
        } => {
            ed.flush(buffer);
            let sels = &ed.views.get(view).filter(|v| v.buffer == buffer)?.sels;
            (ed.buffers.get(buffer)?.version() == version && crate::copy_model::state_of(sels) == selection)
                .then_some((buffer, at..at))
        }
        Place::Capture(owner) => {
            let b = match prepared_for {
                None => capture_target(ed, owner),
                Some(b) if can_replace_capture(ed.buffers.get(b)?) => b,
                // Save As started or finished while the worker prepared the replacement.
                Some(_) => new_capture(ed, owner),
            };
            ed.flush(b);
            Some((b, 0..ed.buffers.get(b)?.text().len()))
        }
    }
}

fn edit_failed(err: impl std::fmt::Display) -> CmdError {
    CmdError::user(err.to_string())
}

/// Keep the prepared rope and share the insertion. Undo in the new scratch
/// buffer should leave it empty, without bringing back the saved notes.
fn insert_into_empty(change: &mut PreparedChange) -> CmdResult {
    let [edit] = change.changes.edits() else {
        return Err(prepared::changed());
    };
    let mut insert = ChangeSet::builder(0);
    insert.replace_shared(0..0, &edit.text);
    change.base = ned_base::Version::ZERO;
    change.changes = insert.build();
    change.inverse = change.changes.invert(&Text::new());
    Ok(())
}

async fn put_text(
    core: &AsyncCx,
    place: Place,
    text: String,
    cancel: &CancelToken,
) -> Result<(BufferId, usize), CmdError> {
    cancel.check()?;
    let len = text.len();
    if len <= PASTE_ON_POOL {
        return core.update(|cx| {
            let (b, range) = resolve_place(cx.editor(), place, None).ok_or(CmdError::Cancelled)?;
            cancel.check()?;
            cx.edit(b)
                .and_then(|mut tx| tx.replace(range.clone(), &text))
                .map_err(edit_failed)?;
            cx.editor().flush(b);
            Ok((b, range.start + len))
        })?;
    }
    let (b, range, base) = core.update(|cx| {
        let ed = cx.editor();
        let (b, range) = resolve_place(ed, place, None).ok_or(CmdError::Cancelled)?;
        let base = ed
            .buffers
            .get(b)
            .map(|buffer| buffer.version())
            .ok_or_else(prepared::changed)?;
        Ok::<_, CmdError>((b, range, base))
    })??;
    let start = range.start;
    let build = move |current: &Text| {
        let mut change = ChangeSet::builder(current.len());
        change.replace(range, &text);
        change.build()
    };
    let mut change = prepare_on_pool(core, b, base, build, cancel).await?;
    core.update(|cx| {
        cancel.check()?;
        let (target, _) = resolve_place(cx.editor(), place, Some(b)).ok_or(CmdError::Cancelled)?;
        if target != b {
            insert_into_empty(&mut change)?;
        }
        cx.edit(target)
            .map_err(edit_failed)?
            .apply_prepared(change)
            .map_err(prepared::refused)?;
        cx.editor().flush(target);
        Ok((target, start + len))
    })?
}

fn capture_into(core: AsyncCx, inv: Invocation, scope: Scope) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (place, dir) = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let buffer = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?;
            let sels = &ed
                .views
                .get(inv.view)
                .filter(|v| v.buffer == inv.buffer)
                .ok_or(CmdError::Cancelled)?
                .sels;
            let place = Place::Point {
                buffer: inv.buffer,
                view: inv.view,
                at: sels.primary().head,
                version: buffer.version(),
                selection: crate::copy_model::state_of(sels),
            };
            Ok::<_, CmdError>((place, ned_core::view::buffer_dir(ed, inv.view)))
        })??;
        let target = chosen_target(&core, &inv, &dir, Need::Read).await?;
        // Keep quit active through preparation of a large edit as well as the history read.
        let _offer = match scope {
            Scope::All => core.keep_interruptible(&inv.cancel),
            _ => None,
        };
        let (_, end) = match target {
            Target::Ned(b, _) => capture_shown(&core, b, scope, place, &inv.cancel).await?,
            Target::External(outside) => {
                let text = external::capture(&core, &outside, scope == Scope::All, &dir, &inv.cancel).await?;
                put_text(&core, place, text, &inv.cancel).await?
            }
        };
        core.update(|cx| {
            if let Some(view) = cx
                .editor()
                .views
                .get_mut(inv.view)
                .filter(|v| v.buffer == inv.buffer)
            {
                view.sels = SelectionSet::new(end);
            }
        })?;
        Ok(())
    })
}

/// Each replacement must remain a single undo step.
fn capture_target(ed: &mut Editor, b: BufferId) -> BufferId {
    if let Some((existing, _)) = ed.buffers.iter().find(|(_, buf)| {
        *buf.props.kind == *CAPTURE_KIND
            && buf.ext.get::<Related>().is_some_and(|title| title.owner == b)
            && can_replace_capture(buf)
    }) {
        return existing;
    }
    new_capture(ed, b)
}

fn new_capture(ed: &mut Editor, b: BufferId) -> BufferId {
    let name = format!("term-capture: {}", manager::buffer_label(ed, b));
    let dir = dir_of(ed, b);
    let id = ed.create_buffer(BufferSpec::scratch(&name).tool(CAPTURE_KIND).in_dir(dir));
    if let Some(capture) = ed.buffers.get_mut(id) {
        capture.ext.insert(Related {
            owner: b,
            prefix: "term-capture: ".into(),
            suffix: "",
        });
    }
    id
}

pub(crate) async fn capture_buffer(core: &AsyncCx, inv: &Invocation, b: BufferId, scope: Scope) -> CmdResult {
    let _offer = match scope {
        Scope::All => core.keep_interruptible(&inv.cancel),
        _ => None,
    };
    let (target, end) = capture_shown(core, b, scope, Place::Capture(b), &inv.cancel).await?;
    inv.cancel.check()?;
    core.update(|cx| {
        let view = display_buffer(cx, target, DisplayAction::Other, DisplayParams::PLAIN);
        if let Some(view) = view.and_then(|v| cx.editor().views.get_mut(v)) {
            view.sels = SelectionSet::new(end);
        }
    })?;
    Ok(())
}

pub(crate) fn text_field(table: &std::collections::BTreeMap<Arc<str>, Value>, key: &str) -> Option<Arc<str>> {
    match table.get(key)? {
        Value::Str(s) => Some(Arc::clone(s)),
        _ => None,
    }
}

/// Keep the program's default name in the spec. [`run`] passes an explicit name separately.
pub(crate) fn run_spec(
    table: &std::collections::BTreeMap<Arc<str>, Value>,
    default_dir: &Path,
) -> Result<TermSpec, CmdError> {
    let argv: Vec<OsString> = match table.get("argv") {
        Some(Value::List(words)) => words
            .iter()
            .map(|w| match w {
                Value::Str(s) => Ok(OsString::from(&**s)),
                _ => Err(CmdError::user("terminal.run: argv holds strings")),
            })
            .collect::<Result<_, _>>()?,
        Some(Value::Str(command)) => ned_core::shell::words("terminal.run: argv", command)?,
        _ => return Err(CmdError::user("terminal.run needs argv")),
    };
    let state = match text_field(table, "state").as_deref() {
        None | Some(CHAR) => TermState::Char,
        Some(COPY) => TermState::Copy,
        Some(other) => return Err(CmdError::user(format!("terminal.run: no state {other}"))),
    };
    let placement = match text_field(table, "placement") {
        None => Placement::Popup,
        Some(name) => placement::named(&name)
            .ok_or_else(|| CmdError::user(format!("terminal.run: no placement {name}")))?,
    };
    let cwd = text_field(table, "cwd").map_or_else(|| default_dir.to_path_buf(), |d| PathBuf::from(&*d));
    let env = match table.get("env") {
        Some(Value::List(entries)) => entries
            .iter()
            .filter_map(Value::as_str)
            .filter_map(ned_core::shell::env_entry)
            .collect(),
        _ => Vec::new(),
    };
    let name = manager::default_name(&argv);
    Ok(TermSpec {
        name,
        kind: TermKind::Command,
        argv,
        cwd,
        env,
        placement,
        state,
        follow: state == TermState::Copy,
    })
}

fn run(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let Some(ArgValue::Value(Value::Map(table))) = args.0.first() else {
        return Err(CmdError::user(
            "terminal.run takes {argv, cwd, name, state, placement}",
        ));
    };
    let dir = inv.directory(cx.editor()).ok_or(CmdError::Cancelled)?;
    let spec = run_spec(table, &dir)?;
    let name = text_field(table, "name");
    manager::spawn_named(cx, spec, name.as_deref()).map(drop)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef {
        args: Arc::from([ArgSpec::ActiveRegion]),
        ..CommandDef::anywhere(
            "terminal.send_region",
            "Run the primary selection or current line in this directory in the default terminal. An in-editor terminal becomes visible and focus stays here.",
            Handler::Async(send_region),
        )
    })?;
    reg.command(CommandDef {
        args: Arc::from([ArgSpec::File {
            prompt: Arc::from("Terminal directory: "),
            must_exist: true,
            dir_only: true,
        }]),
        ..CommandDef::anywhere(
            "terminal.cd",
            "Change the default terminal's directory at its idle prompt. An in-editor terminal becomes visible and focus stays here.",
            Handler::Async(cd_command),
        )
    })?;
    reg.command(CommandDef::anywhere(
        "terminal.insert_screen",
        "In any buffer: insert the default terminal's screen at point.",
        Handler::Async(|core, inv, _| capture_into(core, inv, Scope::Visible)),
    ))?;
    reg.command(CommandDef::anywhere(
        "terminal.insert_history",
        "In any buffer: insert the default terminal's whole history at point.",
        Handler::Async(|core, inv, _| capture_into(core, inv, Scope::All)),
    ))?;
    reg.command(CommandDef::anywhere(
        "terminal.dir",
        "List the default terminal's directory in this window.",
        Handler::Async(list_terminal_dir),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        "terminal.run",
        "Run a command in a new terminal: {argv, cwd, name, state, placement}.",
        Handler::Sync(run),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_as_and_a_second_capture_keep_both_texts_in_either_order() {
        use ned_app::headless::{Harness, HarnessOpts};

        for save_first in [true, false] {
            let mut h = Harness::new(HarnessOpts::default()).expect("editor");
            let owner = h.update(|cx| cx.editor().buffers.by_name("scratch").expect("scratch"));
            let path = h.path("notes.txt");
            let output = "h".repeat(if save_first { 1 } else { PASTE_ON_POOL + 1 });
            let text = output.clone();
            let fresh = h.run("capture during Save As", move |core| async move {
                let cancel = CancelToken::detached();
                let place = Place::Capture(owner);
                let (notes, _) = put_text(&core, place, "my notes\n".into(), &cancel)
                    .await
                    .unwrap();
                let asker = Asker::for_task(&core, cancel.clone()).unwrap().expect("window");
                let destination = save::write_path(&core, notes, asker, path).unwrap();
                let mut saving = std::pin::pin!(save::save_as(&core, notes, destination, &cancel));
                let mut capture = std::pin::pin!(put_text(&core, place, text, &cancel));
                let (fresh, end) = if save_first {
                    assert!(futures_util::poll!(saving.as_mut()).is_pending());
                    let result = capture.await.unwrap();
                    saving.await.unwrap();
                    result
                } else {
                    // Select the old capture and let Save As finish before applying the edit.
                    let budget = core.services().cpu.budget();
                    let permits: Vec<_> =
                        std::iter::from_fn(|| budget.try_acquire(Prio::Interactive)).collect();
                    assert!(futures_util::poll!(capture.as_mut()).is_pending());
                    drop(permits);
                    saving.await.unwrap();
                    core.update(|cx| cx.edit(notes).unwrap().insert(0, "edited ").unwrap())
                        .unwrap();
                    capture.await.unwrap()
                };
                assert_ne!(fresh, notes);
                (fresh, end)
            });
            let (fresh, end) = fresh.expect("capture finished");
            assert_eq!(end, output.len());
            let name = h.update(|cx| {
                let ed = cx.editor();
                ed.flush(fresh);
                let buffer = ed.buffers.get(fresh).unwrap();
                assert_eq!(buffer.text().rope().to_string(), output);
                let name = buffer.name().clone();
                let view = ed.view_showing(owner).unwrap();
                let view = ed.show_buffer(view, fresh);
                ned_core::edit::commit::undo(cx, view, 1, false).unwrap();
                name
            });
            assert_eq!(h.buffer(&name), "", "undo leaves a fresh capture empty");
            assert_eq!(h.fixture().read("notes.txt").as_deref(), Some("my notes\n"));
            let expected = if save_first {
                "my notes\n"
            } else {
                "edited my notes\n"
            };
            assert_eq!(h.buffer("notes.txt"), expected);
        }
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn a_rewrite_before_the_worker_reads_cannot_replace_the_command() {
        use ned_app::headless::{Harness, HarnessOpts};

        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        let result = h.run("read line", |core| async move {
            let shared = crate::record::tests::terminal(
                core.services().rt.clone(),
                ned_core::term::TermWaker::inert(),
            );
            let mut effects = ned_vt::Effects::default();
            let pin = shared.with_backend(|vt| {
                vt.feed(b"echo old", &mut effects);
                shared.finish_feed(&mut effects, &mut Vec::new());
                vt.track(ScreenPoint::default()).expect("pin")
            });
            let cancel = CancelToken::detached();
            let mut read = Box::pin(capture_line(
                &core,
                Arc::clone(&shared),
                shared.content_seq(),
                (pin, false),
                &cancel,
            ));
            shared.with_backend(|vt| {
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(read.as_mut().poll(&mut cx).is_pending());
                vt.feed(b"\recho new", &mut effects);
                shared.finish_feed(&mut effects, &mut Vec::new());
                assert!(vt.resolve(pin).is_some());
            });
            read.await
        });
        assert!(matches!(result, Some(Err(CmdError::Cancelled))));
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn exit_after_a_page_never_adds_or_removes_a_program_line() {
        use ned_proc::{ExitInfo, ExitStatus, OutputSink};

        struct ExitAfterPage(Arc<TerminalShared>);

        impl Hold for ExitAfterPage {
            fn hold<R>(&self, f: impl FnOnce(&mut ned_vt::Backend) -> R) -> R {
                let result = self.0.with_backend(f);
                if !self.0.exited() {
                    let mut sink =
                        pty_handler::PtySink::new(Arc::clone(&self.0), Path::new("."), false, false);
                    sink.exited(&ExitInfo {
                        status: ExitStatus::Code(0),
                        ..ExitInfo::NOT_STARTED
                    });
                }
                result
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        for rows in [0, 300] {
            let shared =
                crate::record::tests::terminal(rt.handle().clone(), ned_core::term::TermWaker::inert());
            let output = format!("{}Process exited with code 0", "printed\n".repeat(rows));
            // Leave room for the footer inside the rows the capture is about to read.
            let screen = format!("{}{}\x1b[5A", output.replace('\n', "\r\n"), "\r\n".repeat(5));
            shared.with_backend(|vt| vt.feed(screen.as_bytes(), &mut ned_vt::Effects::default()));
            let during = ExitAfterPage(Arc::clone(&shared));
            let cancel = CancelToken::never();
            assert_eq!(read_program_output(&during, &shared, &cancel).unwrap(), output);
            assert!(shared.exited());
            assert_eq!(read_program_output(&shared, &shared, &cancel).unwrap(), output);
            assert_eq!(
                read_rows(&shared, Scope::All, None, &cancel).unwrap(),
                format!("{output}\nProcess exited with code 0")
            );
        }
    }

    #[test]
    fn incomplete_pages_never_publish_a_prefix() {
        for last in [Ok(0), Err(ned_vt::VtError::NoValue)] {
            let result = read_range(0..2, &CancelToken::detached(), |rows, out| {
                if rows.start == 0 {
                    out.push_str("first");
                    Ok(1)
                } else {
                    last.clone()
                }
            });
            assert!(result.is_err());
        }
        let cancel = CancelToken::detached();
        let result = read_range(0..2, &cancel, |rows, _| {
            assert_eq!(rows.start, 0);
            cancel.cancel();
            Ok(1)
        });
        assert!(matches!(result, Err(CmdError::Cancelled)));
    }

    fn foreground(pid: u32, line: &str) -> Foreground {
        Foreground {
            pid,
            argv: line.split_whitespace().map(OsString::from).collect(),
            members: Vec::new(),
        }
    }

    #[test]
    fn a_shell_with_startup_arguments_can_receive_an_implicit_send_without_marks() {
        let vt = ned_vt::Backend::new(&ned_vt::TermConfig::default()).expect("a terminal");
        for (line, inferred) in [
            ("cmd.exe /D /K rem", true),
            ("powershell -NoExit -File x.ps1", true),
            ("wsl.exe -d Name", true),
            ("/bin/bash --rcfile x", false),
            ("-zsh -l", false),
            ("fish --init-command setup", false),
        ] {
            let mut job = foreground(7, line);
            let mut spec = manager::shell_spec("dev".into(), PathBuf::new(), Placement::Hidden);
            spec.kind = TermKind::Command;
            spec.argv = job.argv.clone();
            assert_eq!(spec.program_kind(), TermKind::Shell, "{line}");
            if line.starts_with("wsl.exe") {
                job.members.push((8, job.argv.clone(), None));
            }
            let state = PromptState::read(&vt, None, false, Some((7, Some(job))), inferred);
            assert_eq!(state.refusal(Evidence::Shell, "dev"), None, "{line}");
            assert!(state.refusal(Evidence::Waiting, "dev").is_some());
        }
    }

    #[test]
    fn a_confirmed_foreground_child_or_replacement_blocks_an_implicit_send() {
        let vt = ned_vt::Backend::new(&ned_vt::TermConfig::default()).expect("a terminal");
        for (pid, line) in [
            (8, "ssh host"),
            (8, "python"),
            (8, "vim"),
            (7, "bash -c read"),
            (7, "cmd /C more"),
        ] {
            for inferred in [false, true] {
                let job = foreground(pid, line);
                let state =
                    |marked| PromptState::read(&vt, None, marked, Some((7, Some(job.clone()))), inferred);
                assert!(state(true).refusal(Evidence::Shell, "dev").is_some(), "{line}");
                // Without marks Windows cannot distinguish a foreground child from a background job.
                assert_eq!(
                    state(false).refusal(Evidence::Shell, "dev").is_none(),
                    inferred && pid != 7,
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn a_powershell_background_worker_alone_cannot_rule_out_a_prompt() {
        let worker = foreground(8, "powershell.exe -s -NoLogo -NoProfile");
        let activity = |marked, prompt, inferred| shell_activity(7, Some(&worker), marked, prompt, inferred);
        assert!(matches!(activity(true, true, true), ShellActivity::AtPrompt));
        assert!(matches!(activity(true, false, true), ShellActivity::Busy(_)));
        assert!(matches!(
            activity(false, false, true),
            ShellActivity::InferredChild(_)
        ));
        assert!(matches!(activity(true, true, false), ShellActivity::Busy(_)));
        let vt = ned_vt::Backend::new(&ned_vt::TermConfig::default()).expect("a terminal");
        let state = PromptState::read(
            &vt,
            Some(ShellKind::PowerShell),
            false,
            Some((7, Some(worker))),
            true,
        );
        assert!(state.refusal(Evidence::Shell, "dev").is_none());
        assert!(state.refusal(Evidence::NotBusy, "dev").is_none());
        assert!(state.refusal(Evidence::Waiting, "dev").is_some());
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn a_marked_continuation_cannot_receive_an_automatic_enter() {
        let mut vt = ned_vt::Backend::new(&ned_vt::TermConfig::default()).expect("a terminal");
        vt.feed(
            b"\x1b]133;A\x07$ \x1b]133;B\x07printf one > result &&\r\n> ",
            &mut ned_vt::Effects::default(),
        );
        let state = PromptState::read(
            &vt,
            None,
            true,
            Some((7, Some(foreground(7, "bash --rcfile x")))),
            false,
        );
        assert!(state.has_input);
        for evidence in [Evidence::NotBusy, Evidence::Shell, Evidence::Prompt] {
            assert_eq!(state.refusal(evidence, "dev").as_deref(), Some(NO_PROMPT));
        }
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn a_replacement_can_inherit_a_shell_input_mark() {
        let mut vt = ned_vt::Backend::new(&ned_vt::TermConfig::default()).expect("a terminal");
        vt.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07", &mut ned_vt::Effects::default());
        for (line, replacement) in [
            ("bash --rcfile x", None),
            ("bash -c read", Some("bash")),
            ("python", Some("python")),
        ] {
            let job = foreground(7, line);
            let state = PromptState::read(&vt, None, true, Some((7, Some(job))), false);
            assert_eq!(
                state.refusal(Evidence::Shell, "dev").is_none(),
                replacement.is_none(),
                "{line}"
            );
            assert!(state.refusal(Evidence::NotBusy, "dev").is_none());
            match state.activity {
                ShellActivity::Replacement(name) => assert_eq!(Some(name.as_str()), replacement),
                ShellActivity::AtPrompt => assert!(replacement.is_none()),
                _ => panic!("unexpected activity for {line}"),
            }
        }
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn a_cmd_builtin_is_busy_before_the_first_directory_check_ends() {
        use crate::record::{Outgoing, tests};
        use ned_core::term::TermWaker;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime");
        let term = tests::terminal(rt.handle().clone(), TermWaker::inert());
        tests::hold_directory(&term);
        let feed = |bytes: &str| {
            let mut effects = ned_vt::Effects::default();
            term.with_backend(|vt| vt.feed(bytes.as_bytes(), &mut effects));
            let mut items = effects
                .prompts
                .into_iter()
                .map(|mark| Outgoing::Event(TermEvent::Prompt(mark)))
                .collect();
            term.push(&mut items);
        };
        let state = |kind| {
            let leader = Foreground {
                pid: 7,
                argv: vec![OsString::from("cmd.exe")],
                members: Vec::new(),
            };
            term.with_backend(|vt| PromptState::read(vt, Some(kind), false, Some((7, Some(leader))), true))
        };
        feed("\x1b]133;D\x1b\\\x1b]133;A\x1b\\C:\\work>\x1b]133;B\x1b\\");
        assert!(state(ShellKind::Cmd).waits(), "an empty prompt");
        feed(&format!("set /p answer={}", "x".repeat(100)));
        assert!(state(ShellKind::Cmd).waits(), "a wrapped input line");
        feed("\r\nname?");
        assert!(term.take_events(std::time::Instant::now()).is_empty());
        let busy = state(ShellKind::Cmd);
        assert!(busy.has_input);
        assert!(!busy.waits());
        for evidence in [Evidence::NotBusy, Evidence::Prompt] {
            assert!(
                busy.refusal(evidence, "cmd")
                    .is_some_and(|s| s.contains("is busy"))
            );
            // A shell with output marks may still be editing a multiline draft.
            assert_eq!(
                state(ShellKind::PowerShell).refusal(evidence, "ps").as_deref(),
                Some(NO_PROMPT)
            );
        }
    }

    #[test]
    fn only_a_shell_that_waits_at_its_prompt_takes_the_place_of_another() {
        use InputLine::{CmdOutput, Unknown, Waiting};
        use ShellActivity::{AtPrompt, Busy, Unavailable, Unconfirmed};
        let refused = |activity, line, evidence| {
            let state = PromptState {
                activity,
                has_input: false,
                text_follows: false,
                line,
            };
            state.refusal(evidence, "dev").is_some()
        };
        let tee = || Some("tee".to_owned());
        for evidence in [
            Evidence::NotBusy,
            Evidence::Shell,
            Evidence::Prompt,
            Evidence::Waiting,
        ] {
            let prompt = matches!(evidence, Evidence::Prompt | Evidence::Waiting);
            assert!(!refused(AtPrompt, Waiting(0), evidence));
            assert!(refused(Busy("make".to_owned()), Unknown, evidence));
            assert!(refused(AtPrompt, CmdOutput, evidence));
            assert!(refused(Unconfirmed(None), CmdOutput, evidence));
            assert_eq!(
                refused(Unconfirmed(tee()), Unknown, evidence),
                evidence != Evidence::NotBusy
            );
            assert_eq!(refused(Unconfirmed(None), Unknown, evidence), prompt);
            assert_eq!(refused(Unavailable, Unknown, evidence), prompt);
            assert_eq!(
                refused(AtPrompt, Unknown, evidence),
                evidence == Evidence::Waiting
            );
        }
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn command_waits_resume_at_the_unfinished_line_and_restart_on_a_new_command() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let pattern = Regex::new("^needle$").unwrap();
        for source in [Scope::LastOutput, Scope::LastCommand] {
            let shared =
                crate::record::tests::terminal(rt.handle().clone(), ned_core::term::TermWaker::inert());
            let feed =
                |bytes: &[u8]| shared.with_backend(|vt| vt.feed(bytes, &mut ned_vt::Effects::default()));
            let mut scan = OutputScan::new(Arc::clone(&shared), pattern.clone(), source);
            feed(b"\x1b]133;A\x07$ \x1b]133;B\x07build\r\n\x1b]133;C\x07");
            feed(&b"line\r\n".repeat(600));
            feed(b"nee");
            assert!(!scan.step());
            feed(b"dle\r\n");
            assert!(scan.step(), "finish a line across two wakes");
            let top = || shared.with_backend(|vt| screen_top(vt));
            let mutable = top()..604;
            feed(b"one\r\ntwo\r\n");
            assert_eq!(
                cell_rows(&scan.rows()),
                mutable,
                "the rows that could change since the last step"
            );
            assert_eq!(
                cell_rows(&scan.rows()),
                top()..604,
                "a row on the screen can still change"
            );

            // A new command reuses rows above the previous cursor.
            feed(b"\x1b]133;D;0\x07\x1b[H\x1b]133;A\x07$ \x1b]133;B\x07next\r\n\x1b]133;C\x07needle\r\n");
            assert!(scan.step(), "start at the new block");
        }
    }

    #[test]
    fn each_shell_guards_the_whole_command_after_cd() {
        let run = |kind, command| command_line(kind, command, Some(Path::new("work")), true);
        assert_eq!(
            run(ShellKind::Fish, "echo 'one'; echo two"),
            r#"cd work && printf "\033[H\033[22J\033[2J" && eval 'echo \'one\'; echo two'"#
        );
        for shell in [ShellKind::PowerShell, ShellKind::Pwsh] {
            assert_eq!(
                run(shell, "echo one; echo two"),
                "Set-Location -LiteralPath work; if ($?) { Clear-Host; echo one; echo two }"
            );
        }
        assert_eq!(
            run(ShellKind::Cmd, "echo one & echo two"),
            "cd /d work && cls && (echo one & echo two)"
        );
        assert_eq!(
            run(ShellKind::Nu, "echo one; echo two"),
            "do --env { cd work; clear; echo one; echo two }"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test thread runs the generated line in sh"
    )]
    fn a_failed_directory_change_runs_no_part_of_the_command() {
        let missing = Path::new("/nonexistent-directory");
        for command in [
            "echo first; echo ran",
            "echo first || echo ran",
            "false || echo ran # it's",
            "echo first &\nwait; echo ran",
        ] {
            let run = |dir: &Path| {
                let line = command_line(ShellKind::Posix, command, Some(dir), false);
                let out = std::process::Command::new(ned_platform::test_tools::posix_sh())
                    .args(["-c", &line])
                    .output()
                    .expect("sh runs");
                (
                    out.status.success(),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                )
            };
            assert_eq!(run(missing), (false, String::new()), "{command}");
            assert!(
                run(Path::new("/")).1.contains("first") || command.starts_with("false"),
                "{command}"
            );
        }
    }

    #[test]
    fn each_shell_gets_its_own_line() {
        let dir = Path::new("/w/my dir");
        let windows = Path::new("D:/w/my dir");
        let host = ned_platform::test_tools::abs("/w/my dir");
        let host_dir = Path::new(&host);
        let native = ned_platform::path::native(host_dir);
        let native = native.display();
        assert_eq!(
            send_line(ShellKind::Posix, dir, "make it"),
            "cd '/w/my dir' && eval 'printf \"\\033[H\\033[22J\\033[2J\"\nmake it\n'"
        );
        assert_eq!(
            send_line(ShellKind::Fish, Path::new(r"/w/a\'b"), r"echo '\'"),
            "cd '/w/a\\\\\\'b' && eval 'printf \"\\\\033[H\\\\033[22J\\\\033[2J\"\necho \\'\\\\\\'\n'",
            "a backslash and a quote both take a backslash in fish"
        );
        assert_eq!(
            send_line(ShellKind::PowerShell, windows, "echo 'a'"),
            "Set-Location -LiteralPath 'D:\\w\\my dir'; if ($?) { Invoke-Expression 'Clear-Host\necho ''a''\n' }"
        );
        assert_eq!(
            send_line(ShellKind::Pwsh, host_dir, "echo a"),
            format!("Set-Location -LiteralPath '{native}' && Invoke-Expression 'Clear-Host\necho a\n'")
        );
        assert_eq!(
            send_line(ShellKind::Cmd, windows, "dir\n\necho (hi)"),
            "cd /d \"D:\\w\\my dir\" && cls\rdir\recho (hi)",
            "cmd types each line as it is, a `)` ending no block"
        );
        assert_eq!(
            command_line(ShellKind::PowerShell, "rm -r build", Some(windows), true),
            "Set-Location -LiteralPath 'D:\\w\\my dir'; if ($?) { Clear-Host; rm -r build }",
            "5.1 runs the command only in the directory"
        );
        assert_eq!(
            command_line(ShellKind::Pwsh, "make", Some(host_dir), false),
            format!("Set-Location -LiteralPath '{native}' && make")
        );
        assert_eq!(
            command_line(ShellKind::PowerShell, "make", None, true),
            "Clear-Host; make"
        );
        assert_eq!(
            command_line(ShellKind::Posix, "make", Some(dir), true),
            r#"cd '/w/my dir' && printf "\033[H\033[22J\033[2J" && make"#
        );
        assert_eq!(
            cd_line(ShellKind::Fish, dir),
            "cd '/w/my dir'",
            "fish takes POSIX's quotes here"
        );
        assert_eq!(
            [
                Path::new("//server/share/my docs"),
                Path::new("C:/Users/me"),
                Path::new("C:/"),
            ]
            .map(|d| cd_line(ShellKind::Cmd, d)),
            [
                "pushd \"\\\\server\\share\\my docs\"".to_owned(),
                r"cd /d C:\Users\me".to_owned(),
                r"cd /d C:\".to_owned(),
            ],
            "cmd gets the native form of ned's `/` paths, and pushd for a share"
        );
        assert_eq!(
            cd_line(ShellKind::PowerShell, Path::new("//server/share/my docs")),
            r"Set-Location -LiteralPath '\\server\share\my docs'"
        );
        assert_eq!(
            [ShellKind::Posix, ShellKind::Pwsh, ShellKind::Cmd].map(|k| (clear_command(k), separator(k))),
            [
                (r#"printf "\033[H\033[22J\033[2J""#, " && "),
                ("Clear-Host", " && "),
                ("cls", " && ")
            ]
        );
    }
}
