// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Buffer commands and the buffer list. Run kill vetoes before prompting, and ask about
//! live jobs before unsaved edits. `Messages` cannot be recreated.

use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FrameId, ItemKey, KeymapId, ModeId, Pos, UnitId, ViewId};
use ned_core::buffer::kind::{self, Defaults, Group};
use ned_core::buffer::lifecycle::{buffer_jobs, owned_jobs};
use ned_core::buffer::name::file_path;
use ned_core::buffer::provider::{BufferProvider, Refresh};
use ned_core::buffer::{Buffer, BufferFlags, BufferKind, BufferSpec, Role, Visibility};
use ned_core::command::{
    ArgSpec, ArgValue, Args, Choice, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Initial, Invocation,
    Prefix, SourceSpec, StaticPlace, split_many,
};
use ned_core::cx::{AsyncCx, Cx, ReadCx};
use ned_core::edit::{Caps, Origin};
use ned_core::editor::Affected;
use ned_core::editor::Editor;
use ned_core::event::{self, EventKind};
use ned_core::files::save;
use ned_core::list::buffers::{Export, Row, render};
use ned_core::list::table;
use ned_core::list::{Target, Visit, grammar, target};
use ned_core::mode::{Detect, ModeDef, ModeKind, activate};
use ned_core::option::OptType;
use ned_core::prompt::annotation::Field;
use ned_core::prompt::choice;
use ned_core::prompt::{Asker, KeyAnswer, ask, ask_about_buffer, ask_with_default, read_buffer_choice};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::Services;
use ned_core::session::restore;
use ned_core::space;
use ned_core::term::TermActivity;
use ned_core::value::{Handle, ScriptError, Value};
use ned_core::view::display_rule::{self, DisplayAction, DisplayParams};
use ned_search::regex::{CaseMode, Context, Matcher, Pattern, Syntax};
use ned_text::{HistoryPolicy, Text};

const LIST: &str = "Buffer List";

const LIST_MODE: &str = "buffer-list";

const LIST_KIND: &str = "buffer-list";

const RUNNING: &str = "running";

const HIDDEN: &str = "Hidden";

ned_core::declare_options! {
    /// What `buffer.kill_others` keeps besides the buffers windows show: kinds (`quake`, `terminal`,
    /// `help`), roles (`scratch`, `tool`), buffer titles (`notes.txt`), and `running` for every tool's
    /// buffer whose process still runs (a terminal's shell, an agent, a compilation; not a file a
    /// checker reads). A buffer whose own `keep`
    /// is on (`buffer.set_property`) is kept too; `buffer.describe` shows a buffer's kind and role.
    pub KILL_OTHERS_KEEP: Vec<Arc<str>> = "buffers.kill_others_keep",
        default [kind::SCRATCH, kind::QUAKE, RUNNING].map(Arc::from).to_vec(), scopes GLOBAL,
        type OptType::List(Box::new(OptType::Str)),
        example [kind::SCRATCH, kind::QUAKE, RUNNING, "agent", "notes.txt"].map(Arc::from).to_vec();
}

/// A veto or a declined prompt returns `false`. Aborting a prompt returns an error.
pub async fn kill_buffer(core: &AsyncCx, asker: &Asker, buffer: BufferId) -> Result<bool, CmdError> {
    kill_with(core, asker, buffer, |_| Ok(())).await
}

#[derive(PartialEq)]
struct KillState {
    version: ned_base::Version,
    form: ned_core::files::encoding::FileForm,
    file: Option<ned_core::files::FileBinding>,
    bytes: bool,
    text: bool,
    waiting: Option<(u64, &'static str)>,
}

impl KillState {
    fn of(cx: &mut Cx<'_>, buffer: BufferId) -> Result<Self, CmdError> {
        ned_core::edit::commit::commit_buffer(cx, buffer);
        let ed = cx.editor();
        let b = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?;
        Ok(Self {
            version: b.version(),
            form: b.form(),
            file: b.file.clone(),
            bytes: b.is_hex() && b.unsaved_file(),
            text: b.unsaved_text() || b.unsaved_scratch(),
            waiting: ned_core::edit_session::waiting_program(ed, buffer),
        })
    }
}

enum KillChoice {
    Kill,
    Keep,
    Save,
}

struct Approved {
    buffer: BufferId,
    state: KillState,
    jobs: Vec<ned_base::JobId>,
    terminal: Option<TermActivity>,
}

impl Approved {
    /// An answer for one job cannot stop its replacement or a new terminal command.
    fn can_stop(&self, cx: &mut Cx<'_>) -> bool {
        buffer_jobs(cx.services(), self.buffer).all(|job| self.jobs.contains(&job.id))
            && terminal_activity(cx.editor(), self.buffer) == self.terminal
    }
}

fn terminal_activity(ed: &Editor, buffer: BufferId) -> Option<TermActivity> {
    ed.reg.hooks.term_router.as_ref()?.activity(ed, buffer)
}

/// The window and its buffer must both survive a stale answer.
pub(crate) async fn kill_with(
    core: &AsyncCx,
    asker: &Asker,
    buffer: BufferId,
    close_window: impl Fn(&mut Editor) -> CmdResult,
) -> Result<bool, CmdError> {
    confirm_with(core, asker, buffer, |cx, approval| {
        if !approval.can_stop(cx) {
            return Err(CmdError::user(
                "The buffer's running jobs changed. Try closing it again",
            ));
        }
        close_window(cx.editor())?;
        ned_core::edit_session::kill_confirmed(cx, buffer);
        Ok(())
    })
    .await
}

async fn confirm_with(
    core: &AsyncCx,
    asker: &Asker,
    buffer: BufferId,
    mut accept: impl FnMut(&mut Cx<'_>, Approved) -> CmdResult,
) -> Result<bool, CmdError> {
    let state = core.read(|r| {
        let ed = r.editor();
        let b = ed.buffers.get(buffer)?;
        Some((
            Arc::clone(b.name()),
            ed.messages.buffer == Some(buffer),
            terminal_activity(ed, buffer),
        ))
    })?;
    let Some((name, log, terminal)) = state else {
        return Err(CmdError::user("No such buffer"));
    };
    if log {
        return Err(CmdError::user(format!("{name} keeps the editor's messages")));
    }
    match event::query(core, EventKind::BufferKillQuery, Some(buffer), Vec::new()).await {
        Ok(()) => {}
        Err(event::Veto::By(_)) => return Ok(false),
        Err(event::Veto::Quit) => return Err(CmdError::Quit),
    }
    if !kind_allows(core, buffer).await? {
        return Ok(false);
    }
    let mut jobs = Vec::new();
    let mut query = false;
    for job in buffer_jobs(core.services(), buffer) {
        query |= job.query_on_exit;
        jobs.push(job.id);
    }
    if query && !confirm_jobs(core, asker, buffer).await? {
        return Ok(false);
    }
    loop {
        let state = core.update(|cx| KillState::of(cx, buffer))??;
        let choice = confirm_contents(core, asker, buffer, &state).await?;
        let saved = match choice {
            KillChoice::Keep => return Ok(false),
            KillChoice::Kill => false,
            KillChoice::Save => {
                if core.update(|cx| KillState::of(cx, buffer))?? != state {
                    continue;
                }
                if !save::save_for_close(core, buffer, &asker.cancel).await? {
                    return Ok(false);
                }
                true
            }
        };
        if core.update(|cx| {
            let current = KillState::of(cx, buffer)?;
            // A save can update file metadata or give a scratch buffer a file.
            if saved {
                let moved = state.file.as_ref().is_some_and(|before| {
                    current
                        .file
                        .as_ref()
                        .is_none_or(|after| after.path != before.path)
                });
                if current.waiting != state.waiting
                    || current.version != state.version
                    || moved
                    || current.text
                    || current.bytes
                {
                    return Ok(false);
                }
            } else if current != state {
                return Ok(false);
            }
            accept(
                cx,
                Approved {
                    buffer,
                    state: current,
                    jobs: std::mem::take(&mut jobs),
                    terminal,
                },
            )?;
            Ok::<_, CmdError>(true)
        })?? {
            return Ok(true);
        }
    }
}

async fn confirm_contents(
    core: &AsyncCx,
    asker: &Asker,
    buffer: BufferId,
    state: &KillState,
) -> Result<KillChoice, CmdError> {
    let notice = state
        .waiting
        .map(|(_, program)| format!("{program} is waiting. "))
        .unwrap_or_default();
    let yes = if state.bytes {
        matches!(
            ask_about_buffer(core, asker.clone(), buffer, move |name| format!(
                "{notice}{name} has unsaved bytes; kill anyway?"
            ))
            .await?,
            ArgValue::Bool(true)
        )
    } else if state.text {
        return confirm_modified(core, asker, buffer, &notice).await;
    } else if let Some((_, program)) = state.waiting {
        matches!(
            ask_about_buffer(core, asker.clone(), buffer, move |name| format!(
                "{program} is waiting for {name}. Kill the buffer?"
            ))
            .await?,
            ArgValue::Bool(true)
        )
    } else {
        ned_core::list::editable::confirm_discard(core, asker, buffer).await?
    };
    Ok(if yes { KillChoice::Kill } else { KillChoice::Keep })
}

/// Allow the kill after a callback error so a broken kind cannot keep its buffers forever.
/// Interruption or cancellation still quits the command.
async fn kind_allows(core: &AsyncCx, buffer: BufferId) -> Result<bool, CmdError> {
    let Some(query) = core.read(|r| kind::kill_query(r.editor(), buffer))? else {
        return Ok(true);
    };
    let args = vec![Value::Handle(Handle::Buffer(buffer))];
    match event::ask_callback(core, &query, args).await {
        Ok(answer) => Ok(event::bus::truthy(&answer)),
        Err(ScriptError::Interrupted(_) | ScriptError::Cancelled) => Err(CmdError::Quit),
        Err(err) => {
            core.update(|cx| {
                cx.editor()
                    .report_error("a buffer kind's kill query", &CmdError::from(err))
            })?;
            Ok(true)
        }
    }
}

async fn confirm_jobs(core: &AsyncCx, asker: &Asker, buffer: BufferId) -> Result<bool, CmdError> {
    Ok(matches!(
        ask_about_buffer(core, asker.clone(), buffer, |name| format!(
            "Buffer \"{name}\" has a running process; kill it?"
        ))
        .await?,
        ArgValue::Bool(true)
    ))
}

async fn confirm_modified(
    core: &AsyncCx,
    asker: &Asker,
    buffer: BufferId,
    notice: &str,
) -> Result<KillChoice, CmdError> {
    let keys = format!("(\\[{}], \\[{}], \\[{KILL_SAVE}]) ", choice::YES, choice::NO);
    loop {
        let notice = notice.to_owned();
        let KeyAnswer::Answer(answer) = read_buffer_choice(
            core,
            asker.clone(),
            KILL_MODIFIED_MAP,
            buffer,
            move |name| format!("{notice}Buffer {name} modified; kill anyway? "),
            &keys,
        )
        .await?
        else {
            continue;
        };
        match &*answer {
            choice::YES => return Ok(KillChoice::Kill),
            choice::NO => return Ok(KillChoice::Keep),
            KILL_SAVE => return Ok(KillChoice::Save),
            _ => {}
        }
    }
}

pub const KILL_MODIFIED_MAP: &str = "question:unsaved-changes";

const KILL_SAVE: &str = "buffer.kill_save";

fn named(ed: &Editor, answer: &ArgValue, current: BufferId) -> Result<BufferId, CmdError> {
    match answer {
        ArgValue::Buffer(b) => Ok(*b),
        ArgValue::Text(name) if name.is_empty() => Ok(current),
        ArgValue::Text(name) => ed
            .buffers
            .by_name(name)
            .ok_or_else(|| CmdError::user(format!("No buffer named {name}"))),
        _ => Ok(current),
    }
}

fn show_other(cx: &mut Cx<'_>, inv: &Invocation, args: &Args, how: Visit) -> CmdResult {
    let answer = args.get(0).ok_or_else(|| CmdError::user("No buffer given"))?;
    let buffer = named(cx.editor(), answer, inv.buffer)?;
    if how == Visit::Preview {
        display_rule::display_unselected(cx, inv.view, buffer, DisplayAction::Other, DisplayParams::PLAIN)
            .ok_or_else(|| CmdError::user("No window to show it in"))?;
    } else {
        target::show(cx, buffer, how)?;
    }
    Ok(())
}

fn kill(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let answer = match args.get(0) {
            // A caller can supply a name or an ID. `act.at_point` passes the ID.
            Some(ArgValue::Text(name)) => ArgValue::Text(Arc::clone(name)),
            Some(ArgValue::Buffer(b)) => ArgValue::Buffer(*b),
            _ => {
                let current =
                    core.read(|r| r.editor().buffers.get(inv.buffer).map(|b| Arc::clone(b.name())))?;
                let spec = ArgSpec::Choose {
                    prompt: Arc::from(format!("Kill buffer (default {}): ", current.unwrap_or_default())),
                    source: SourceSpec::Named(Arc::from("buffer-names")),
                };
                ask(&core, Asker::of(&inv), &spec, None).await?
            }
        };
        let buffer = core.read(|r| named(r.editor(), &answer, inv.buffer))??;
        kill_buffer(&core, &Asker::of(&inv), buffer).await.map(drop)
    })
}

fn kill_current(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { kill_buffer(&core, &Asker::of(&inv), inv.buffer).await.map(drop) })
}

/// An interrupted question leaves the entire batch open. Earlier answers only cover
/// the versions and file bindings the user saw when answering.
async fn confirmed(
    core: &AsyncCx,
    inv: &Invocation,
    buffers: &[BufferId],
) -> Result<Vec<Approved>, CmdError> {
    let mut accepted = Vec::new();
    let asker = Asker::of(inv);
    for &buffer in buffers {
        if let Some(buffer) = core.read(|r| {
            let ed = r.editor();
            restore::live(ed, buffer).filter(|id| Some(*id) != ed.messages.buffer)
        })? {
            confirm_with(core, &asker, buffer, |_, approval| {
                accepted.push(approval);
                Ok(())
            })
            .await?;
        }
    }
    inv.cancel.check()?;
    Ok(accepted)
}

fn close_buffers(cx: &mut Cx<'_>, accepted: Vec<Approved>) -> usize {
    let mut killed = 0;
    for approval in accepted {
        let buffer = approval.buffer;
        if cx.editor().buffers.get(buffer).is_some()
            && KillState::of(cx, buffer).is_ok_and(|current| current == approval.state)
            && approval.can_stop(cx)
        {
            ned_core::edit_session::kill_confirmed(cx, buffer);
            killed += 1;
        }
    }
    killed
}

#[derive(Default)]
struct Batch {
    targets: Vec<BufferId>,
    kept: Vec<BufferId>,
}

async fn kill_all(
    core: &AsyncCx,
    inv: &Invocation,
    select: impl Fn(&ReadCx<'_>) -> Result<Batch, CmdError>,
) -> CmdResult {
    let Batch { targets, kept } = core.read(&select)??;
    let mut accepted = confirmed(core, inv, &targets).await?;
    core.update(|cx| {
        // The questions can outlive a change of window, keep policy, group or file name.
        let still: std::collections::HashSet<_> = select(&cx.reader())?.targets.into_iter().collect();
        accepted.retain(|target| still.contains(&target.buffer));
        let killed = close_buffers(cx, accepted);
        let ed = cx.editor();
        // Show declined targets before automatic exemptions when the list is abbreviated.
        let kept: Vec<_> = targets
            .into_iter()
            .chain(kept)
            .filter_map(|id| Some(Arc::clone(ed.buffers.get(restore::live(ed, id)?)?.name())))
            .collect();
        ed.message_literal(report(killed, &kept));
        Ok(())
    })?
}

fn kill_space(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (id, buffers) = space::read_kill(&core, &inv).await?;
        let mut accepted = confirmed(&core, &inv, &buffers).await?;
        core.update(|cx| {
            if !accepted.is_empty() {
                let still = space::still_killable(cx.editor(), id);
                accepted.retain(|target| still.contains(&target.buffer));
            }
            space::kill(cx.editor(), id)?;
            close_buffers(cx, accepted);
            Ok(())
        })?
    })
}

fn report(killed: usize, kept: &[Arc<str>]) -> String {
    const SHOWN: usize = 5;
    let mut text = format!("Killed {killed} buffer(s)");
    if !kept.is_empty() {
        let names: Vec<&str> = kept.iter().take(SHOWN).map(|name| &**name).collect();
        let more = if kept.len() > SHOWN { ", …" } else { "" };
        text.push_str(&format!("; kept {}{more}", names.join(", ")));
    }
    text.push('.');
    text
}

/// A file read by a checker must not count as a running tool buffer.
fn protected(b: &Buffer, keep: &[Arc<str>], running: impl Fn(BufferId) -> bool) -> bool {
    b.props.keep
        || keep.iter().any(|entry| {
            *entry == b.props.kind
                || **entry == *b.props.role.name()
                || entry == b.name()
                || (**entry == *RUNNING && b.props.role == Role::Tool && running(b.id))
        })
}

fn offered(ed: &Editor, id: BufferId, b: &Buffer) -> bool {
    Some(id) != ed.messages.buffer && !b.props.is_internal()
}

fn others(ed: &Editor, sv: &Services) -> Batch {
    let shown: Vec<BufferId> = ed.views.iter().map(|(_, v)| v.buffer).collect();
    let keep = ned_core::option::opt(ed, KILL_OTHERS_KEEP, BufferId::default(), ViewId::default());
    let mut batch = Batch::default();
    for (id, b) in ed.buffers.iter() {
        if shown.contains(&id) || !offered(ed, id, b) {
            continue;
        }
        if protected(b, &keep, |_| !owned_jobs(sv, b).is_empty()) {
            batch.kept.push(id);
        } else {
            batch.targets.push(id);
        }
    }
    batch
}

fn kill_others(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { kill_all(&core, &inv, |r| Ok(others(r.editor(), r.services()))).await })
}

fn choices_of(ed: &Editor, defaults: &Defaults, b: &Buffer) -> Vec<Arc<str>> {
    let mut of = vec![Arc::from(Group::of(ed, &b.props).title())];
    if defaults.visibility(&b.props) == Visibility::Hidden {
        of.push(Arc::from(HIDDEN));
    }
    of.push(Arc::clone(&b.props.kind));
    of
}

fn killable(ed: &Editor, current: BufferId) -> Vec<(BufferId, Vec<Arc<str>>)> {
    let defaults = Defaults::of(ed);
    ed.buffers
        .iter()
        .filter(|(id, b)| *id != current && offered(ed, *id, b))
        .map(|(id, b)| (id, choices_of(ed, &defaults, b)))
        .collect()
}

fn kill_choices(killable: &[(BufferId, Vec<Arc<str>>)]) -> Vec<Choice> {
    let count = |name: &str| {
        killable
            .iter()
            .filter(|(_, of)| of.iter().any(|c| &**c == name))
            .count()
    };
    let mut names: Vec<Arc<str>> = Group::ALL
        .iter()
        .map(|g| Arc::from(g.title()))
        .chain([Arc::from(HIDDEN)])
        .collect();
    let mut kinds: Vec<Arc<str>> = killable
        .iter()
        .filter_map(|(_, of)| of.last().cloned())
        .filter(|kind| !names.contains(kind))
        .collect();
    kinds.sort();
    kinds.dedup();
    names.extend(kinds);
    names
        .into_iter()
        .map(|name| (count(&name), name))
        .filter(|(n, _)| *n > 0)
        .map(|(n, name)| Choice::new(name, vec![Field::value(format!("{n} buffer(s)"), 0)]))
        .collect()
}

fn chosen_buffers(
    ed: &Editor,
    killable: &[(BufferId, Vec<Arc<str>>)],
    chosen: &[&str],
    matcher: &Matcher,
) -> Result<Batch, CmdError> {
    let matches = |text: &str| {
        matcher
            .is_match(text.as_bytes())
            .map_err(|e| CmdError::user(e.to_string()))
    };
    let mut batch = Batch::default();
    let defaults = Defaults::of(ed);
    for (id, _) in killable {
        let Some(b) = ed.buffers.get(*id).filter(|b| offered(ed, *id, b)) else {
            continue;
        };
        if !choices_of(ed, &defaults, b)
            .iter()
            .any(|c| chosen.contains(&&**c))
        {
            continue;
        }
        let path = file_path(b).map(ned_platform::path::shown);
        if !(matches(b.name())? || path.as_deref().map(matches).transpose()? == Some(true)) {
            continue;
        }
        if b.props.keep {
            batch.kept.push(*id);
        } else {
            batch.targets.push(*id);
        }
    }
    Ok(batch)
}

fn kill_matching(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let candidates = core.read(|r| killable(r.editor(), inv.buffer))?;
        let choices = kill_choices(&candidates);
        if choices.is_empty() {
            return Err(CmdError::user("No other buffer to kill"));
        }
        let spec = ArgSpec::Choose {
            prompt: Arc::from("Kill buffers of: "),
            source: SourceSpec::Many {
                each: Box::new(SourceSpec::Annotated(Arc::from(choices))),
                initial: None,
            },
        };
        let ArgValue::Text(answer) = ask(&core, Asker::of(&inv), &spec, None).await? else {
            return Ok(());
        };
        let chosen: Vec<&str> = split_many(&answer).collect();
        if chosen.is_empty() {
            return Err(CmdError::user("No group chosen"));
        }
        let spec = ArgSpec::Text {
            prompt: Arc::from("Whose name or file matches (regexp, empty for all): "),
            history: None,
            initial: Initial::Empty,
        };
        let ArgValue::Text(regexp) = ask(&core, Asker::of(&inv), &spec, None).await? else {
            return Ok(());
        };
        let matcher = Pattern::compile(&regexp, Syntax::Emacs, CaseMode::Fold, Context::Picker)
            .and_then(|pattern| pattern.matcher())
            .map_err(|e| CmdError::user(e.to_string()))?;
        kill_all(&core, &inv, |r| {
            chosen_buffers(r.editor(), &candidates, &chosen, &matcher)
        })
        .await
    })
}

/// The selected candidate or row takes precedence over the window behind it.
fn rename(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let target = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            if let Some(arg) = args.get(0) {
                return named(ed, arg, inv.buffer);
            }
            if let Some(id) = ned_core::prompt::buffer::innermost(ed, inv.frame)
                && let Some(target) = ed
                    .reg
                    .hooks
                    .prompt_completer
                    .as_ref()
                    .and_then(|c| c.rename_target(ed, id))
            {
                return target;
            }
            let b = ed
                .buffers
                .get(inv.buffer)
                .ok_or_else(|| CmdError::user("The buffer is gone"))?;
            if let Some(row) = b.ext.get::<ned_core::buffer::name::RenameRow>() {
                return (row.0)(ed, inv.view, inv.buffer);
            }
            if is_list(ed, inv.buffer) || ned_core::jobs_ui::list_id(ed) == Some(inv.buffer) {
                let item = ed
                    .views
                    .get(inv.view)
                    .and_then(|v| b.items.at(v.sels.primary().head))
                    .and_then(|k| b.items.get(k));
                return match item.and_then(|i| i.target.as_ref()) {
                    Some(Target::Buffer(target)) => Ok(*target),
                    _ => Err(CmdError::user("No buffer on this line")),
                };
            }
            Ok(inv.buffer)
        })??;
        ned_core::buffer::name::ask_rename(&core, Asker::of(&inv), target).await
    })
}

#[derive(Clone, Copy)]
struct ListedFor {
    frame: FrameId,
    space: space::SpaceId,
    current: BufferId,
    files_only: bool,
}

impl ListedFor {
    fn includes(self, b: &Buffer) -> bool {
        !b.props.is_internal() && (!self.files_only || file_path(b).is_some())
    }
}

fn rows(ed: &Editor, listed: ListedFor, grouped: bool) -> Vec<Row> {
    let held = space::held_in(ed, listed.space);
    let own = space::own_buffers(ed);
    let local = |id: &BufferId| held.is_some_and(|held| held.contains(id));
    let mut rows: Vec<Row> = ed
        .buffers
        .iter()
        .filter(|(id, b)| listed.includes(b) && (!own || local(id)))
        .filter_map(|(id, _)| Row::of(ed, id, listed.current))
        .collect();
    rows.sort_by_key(|row| {
        let group = if grouped {
            Group::ALL.iter().position(|&g| g == row.group)
        } else {
            None
        };
        (group, !local(&row.buffer))
    });
    rows
}

struct Listing {
    listed: ListedFor,
    rows: std::collections::HashMap<BufferId, (Row, ItemKey)>,
    grouped: bool,
    size_width: usize,
    mode_width: usize,
}

impl Listing {
    /// Update one row. A changed maximum column width also realigns the cached rows.
    fn update_item(&mut self, items: &mut ned_core::list::index::ItemIndex, row: Row, key: ItemKey) {
        let id = row.buffer;
        let Some((old, _)) = self.rows.get(&id) else {
            return;
        };
        let widths = |r: &Row| (r.size_text().map_or(0, |s| s.len()), r.mode.chars().count());
        let (old_size, old_mode) = widths(old);
        let (size, mode) = widths(&row);
        let realign = (old_size == self.size_width && size < old_size)
            || size > self.size_width
            || (old_mode == self.mode_width && mode < old_mode)
            || mode > self.mode_width;
        self.rows.insert(id, (row, key));
        let previous = (self.size_width, self.mode_width);
        if realign {
            (self.size_width, self.mode_width) = self
                .rows
                .values()
                .map(|(row, _)| widths(row))
                .fold((0, 0), |(a, b), (c, d)| (a.max(c), b.max(d)));
        }
        let mut renew = |row: &Row, key| {
            let group = items
                .get(key)
                .and_then(|item| item.payload.as_ref())
                .and_then(|p| p.downcast_ref::<table::TableRow>())
                .and_then(|t| t.group.clone());
            let item = ned_core::list::buffers::row_item(
                row,
                row.size_text().as_deref(),
                self.size_width,
                self.mode_width,
                group,
            );
            items.renew(key, item);
        };
        if previous != (self.size_width, self.mode_width) {
            for (row, key) in self.rows.values() {
                renew(row, *key);
            }
        } else if let Some((row, key)) = self.rows.get(&id) {
            renew(row, *key);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Marks {
    Keep,
    Clear,
}

struct Spot {
    view: ViewId,
    buffer: Option<BufferId>,
    line: usize,
    column: usize,
}

/// Keep each window on the same buffer, or on the row that replaced a killed buffer.
fn fill_list(cx: &mut Cx<'_>, list: BufferId, marks: Marks) -> CmdResult {
    let ed = cx.editor();
    let Some(listed) = listed_for(ed, list) else {
        return Ok(());
    };
    let grouped = table::grouped(ed, list);
    let rows = rows(ed, listed, grouped);
    fill_rows(cx, list, rows, grouped, marks)
}

fn fill_rows(cx: &mut Cx<'_>, list: BufferId, rows: Vec<Row>, grouped: bool, marks: Marks) -> CmdResult {
    let ed = cx.editor();
    ed.flush(list);
    let (saving, killing) = match marks {
        Marks::Keep => marked(ed, list),
        Marks::Clear => (Vec::new(), Vec::new()),
    };
    let points = spots(ed, list);
    let (mut text, mut items) = render(&rows, grouped);
    for (range, item) in &items {
        let Some(Target::Buffer(b)) = item.target else {
            continue;
        };
        // A row starts with its three ASCII mark columns (`list::buffers::row_text`).
        if killing.contains(&b) {
            text.replace_range(range.start..range.start + 1, "D");
        }
        if saving.contains(&b) {
            text.replace_range(range.start + 2..range.start + 3, "S");
        }
    }
    if let Some(export) = ed.buffers.get(list).and_then(|b| b.ext.get::<Export>()) {
        text.insert_str(0, &export.header);
        for (range, _) in &mut items {
            range.start += export.header.len();
            range.end += export.header.len();
        }
    }
    let len = ed.buffers.get(list).map_or(0, |b| b.text().len());
    let mut tx = cx
        .edit_with(list, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(|e| CmdError::user(e.to_string()))?;
    tx.replace(0..len, &text)
        .map_err(|e| CmdError::user(e.to_string()))?;
    let ed = cx.editor();
    ed.flush(list);
    let Some(b) = ed.buffers.get_mut(list) else {
        return Ok(());
    };
    let text = b.text();
    for spot in points {
        let row = spot
            .buffer
            .and_then(|b| {
                items
                    .iter()
                    .find(|(_, item)| matches!(item.target, Some(Target::Buffer(t)) if t == b))
            })
            .or_else(|| items.get(spot.line));
        let at = row.map_or(text.len(), |(range, _)| {
            text.floor_char_boundary(range.start + spot.column.min(range.end - range.start))
        });
        if let Some(v) = ed.views.get_mut(spot.view) {
            let i = v.sels.primary_index();
            v.sels.set(i, ned_text::Selection::at(at));
        }
    }
    let keys = b.derived().items.replace_all(items);
    if let Some(listing) = b.ext.get_mut::<Listing>() {
        listing.grouped = grouped;
        listing.size_width = rows
            .iter()
            .filter_map(Row::size_text)
            .map(|s| s.len())
            .max()
            .unwrap_or(0);
        listing.mode_width = rows.iter().map(|row| row.mode.chars().count()).max().unwrap_or(0);
        listing.rows = rows
            .into_iter()
            .zip(keys)
            .map(|(row, key)| (row.buffer, (row, key)))
            .collect();
    } else if let Some(export) = b.ext.get_mut::<Export>() {
        export.rows = rows;
    }
    table::show(ed, list);
    Ok(())
}

fn spots(ed: &Editor, list: BufferId) -> Vec<Spot> {
    let Some(text) = ed.buffers.get(list).map(Buffer::text) else {
        return Vec::new();
    };
    ed.views
        .iter()
        .filter(|(_, v)| v.buffer == list)
        .map(|(view, v)| {
            let head = v.sels.primary().head.min(text.len());
            let line = text.line_of(head);
            let range = text.line_range(line);
            Spot {
                view,
                buffer: row_buffer(ed, list, &range),
                line: usize::try_from(line).unwrap_or(usize::MAX),
                column: head - range.start,
            }
        })
        .collect()
}

struct ListProvider;

impl BufferProvider for ListProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move { cx.update(|cx| fill_list(cx, buf, Marks::Keep))? })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("the buffer list")
    }
}

#[derive(Default, PartialEq)]
struct Watched {
    visible: Vec<BufferId>,
    generation: u64,
    own: bool,
}

/// Update exported rows in place by ID. Rerunning the search could drop the renamed row.
fn buffers_renamed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(target))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    ed.flush(*target);
    let lists: Vec<_> = ed
        .buffers
        .iter()
        .filter_map(|(id, b)| {
            let export = b.ext.get::<Export>()?;
            let index = export.rows.iter().position(|row| row.buffer == *target)?;
            let mut rows = export.rows.clone();
            let mut current = Row::of(ed, *target, BufferId::default())?;
            if !current.file.is_empty() {
                current.detail.clone_from(&rows[index].detail);
            }
            rows[index] = current;
            Some((id, rows, table::grouped(ed, id)))
        })
        .collect();
    for (list, rows, grouped) in lists {
        fill_rows(cx, list, rows, grouped, Marks::Keep)?;
    }
    Ok(Value::Nil)
}

/// The background step runs before publish. The buffer store records mutations even for changes
/// without an event, such as toggling read-only.
fn refresh_step(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    if ed.ext.get::<Watched>().is_none() {
        return;
    }
    let mut visible = Vec::new();
    for view in ned_core::view::ops::visible_windows(ed) {
        let ed = cx.editor();
        let Some(list) = ed.views.get(view).map(|v| v.buffer) else {
            continue;
        };
        if listed_for(ed, list).is_none() {
            continue;
        }
        match local_list(cx, view, list) {
            Ok(id) if !visible.contains(&id) && !ned_core::list::editable::is_editing(cx.editor(), id) => {
                visible.push(id)
            }
            Ok(_) => {}
            Err(err) => cx.editor().report_error("buffer list", &err),
        }
    }
    let ed = cx.editor();
    let Some(watched) = ed.ext.get::<Watched>() else {
        return;
    };
    if visible.is_empty() && watched.visible.is_empty() {
        return;
    }
    let next = Watched {
        visible,
        generation: space::generation(ed),
        own: space::own_buffers(ed),
    };
    let changed = watched != &next;
    let affected = ed.buffers.listing_changes(!next.visible.is_empty());
    for &list in &next.visible {
        let ed = cx.editor();
        let Some(listing) = ed.buffers.get(list).and_then(|b| b.ext.get::<Listing>()) else {
            continue;
        };
        let listed = listing.listed;
        let rebuild = changed || table::grouped(ed, list) != listing.grouped;
        let result = match &affected {
            Affected::Keys(ids) if !rebuild => update_rows(cx, list, listed, ids.iter().copied()),
            _ => fill_list(cx, list, Marks::Keep),
        };
        if let Err(err) = result {
            cx.editor().report_error("buffer list", &err);
        }
    }
    if changed {
        cx.editor().ext.insert(next);
    }
}

fn update_rows(
    cx: &mut Cx<'_>,
    list: BufferId,
    listed: ListedFor,
    ids: impl IntoIterator<Item = BufferId>,
) -> CmdResult {
    for id in ids.into_iter().filter(|&id| id != list) {
        let ed = cx.editor();
        ed.flush(id);
        ed.flush(list);
        let Some(buffer) = ed.buffers.get(list) else {
            return Ok(());
        };
        let Some(listing) = buffer.ext.get::<Listing>() else {
            return Ok(());
        };
        let shown = ed.buffers.get(id).is_some_and(|b| listed.includes(b))
            && (!space::own_buffers(ed) || space::holds(ed, listed.space, id));
        let old = listing.rows.get(&id);
        if shown != old.is_some() {
            return fill_list(cx, list, Marks::Keep);
        }
        let Some((old, key)) = old else { continue };
        let Some(row) = Row::of(ed, id, listed.current) else {
            continue;
        };
        if old == &row {
            continue;
        }
        if listing.grouped && old.group != row.group {
            return fill_list(cx, list, Marks::Keep);
        }
        let key = *key;
        let mut line = ned_core::list::buffers::row_text(&row);
        if let Some(mark) = buffer
            .items
            .range(key)
            .and_then(|r| mark_columns(buffer.text(), &r))
        {
            if mark[0] == 'D' {
                line.replace_range(0..1, "D");
            }
            if mark[2] == 'S' {
                line.replace_range(2..3, "S");
            }
        }
        ned_core::list::update_row(cx, list, key, &line)?;
        if let Some(b) = cx.editor().buffers.get_mut(list)
            && let Some(listing) = b.ext.get_mut::<Listing>()
        {
            listing.update_item(&mut b.items, row, key);
        }
    }
    Ok(())
}

fn listed_for(ed: &Editor, list: BufferId) -> Option<ListedFor> {
    Some(ed.buffers.get(list)?.ext.get::<Listing>()?.listed)
}

fn owned_list(ed: &Editor, frame: FrameId, space: space::SpaceId) -> Option<BufferId> {
    ed.buffers.iter().find_map(|(id, b)| {
        let owner = b.ext.get::<Listing>()?.listed;
        (owner.frame == frame && owner.space == space).then_some(id)
    })
}

/// A new frame or a restored window can inherit a list without calling `buffer.list`.
fn local_list(cx: &mut Cx<'_>, view: ViewId, list: BufferId) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let Some(listed) = listed_for(ed, list) else {
        return Ok(list); // Switcher export.
    };
    let frame = ed.frame_showing(view).ok_or(CmdError::Cancelled)?;
    let space = space::space_of(ed, frame);
    if frame == listed.frame && space == listed.space {
        return Ok(list);
    }
    if ned_core::view::flushed_buffer_of(ed, view)? != list {
        return Err(CmdError::Cancelled);
    }
    let text = ed.buffers.get(list).ok_or(CmdError::Cancelled)?.text();
    let head = ed.views[view].sels.primary().head.min(text.len());
    let line = text.line_range(text.line_of(head));
    let target = row_buffer(ed, list, &line);
    let local = match owned_list(ed, frame, space) {
        Some(local) => {
            fill_list(cx, local, Marks::Keep)?;
            local
        }
        None => {
            let owner = ListedFor {
                frame,
                space,
                ..listed
            };
            prepare_list(cx, owner)?
        }
    };
    let ed = cx.editor();
    ed.show_buffer(view, local);
    if let Some(target) = target
        && let Some(listing) = ed.buffers.get(local).and_then(|b| b.ext.get::<Listing>())
        && let Some(&(_, key)) = listing.rows.get(&target)
    {
        grammar::goto_item(cx, view, local, key);
    }
    Ok(local)
}

fn prepare_list(cx: &mut Cx<'_>, listed: ListedFor) -> Result<BufferId, CmdError> {
    let existing = owned_list(cx.editor(), listed.frame, listed.space);
    let list = match existing {
        Some(b) => b,
        None => {
            let spec = BufferSpec {
                history: HistoryPolicy::None,
                flags: BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS,
                ..BufferSpec::new(LIST, BufferKind::Special).tool(LIST_KIND)
            };
            let b = cx.editor().create_panel(spec);
            cx.emit(EventKind::BufferCreated, Some(b), Vec::new());
            b
        }
    };
    let ed = cx.editor();
    if let Some(mode) = ned_core::mode::named(ed, LIST_MODE)
        && ed.buffers.get(list).is_some_and(|b| b.major != mode)
    {
        activate::set_major(cx, list, mode)?;
    }
    let ed = cx.editor();
    ed.ext.get_or_default::<Watched>();
    if let Some(b) = ed.buffers.get_mut(list) {
        b.provider = Some(Rc::new(ListProvider));
        b.ext.insert(Listing {
            listed,
            rows: Default::default(),
            grouped: false,
            size_width: 0,
            mode_width: 0,
        });
    }
    fill_list(cx, list, Marks::Keep)?;
    Ok(list)
}

fn list(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let listed = ListedFor {
        frame: inv.frame,
        space: space::space_of(cx.editor(), inv.frame),
        current: inv.buffer,
        files_only: inv.prefix.is_given(),
    };
    let list = prepare_list(cx, listed)?;
    display_rule::display_buffer(
        cx,
        list,
        DisplayAction::Other,
        DisplayParams {
            select: true,
            ..DisplayParams::PLAIN
        },
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Kill,
    Save,
    Clear,
    ToggleKill,
}

/// The three columns are current (`.`) or kill (`D`), read-only (`%`), and modified (`*`) or save (`S`).
fn mark_columns(text: &Text, line: &Range<Pos>) -> Option<[char; 3]> {
    let mut chars = text.chunks(line.clone()).flat_map(str::chars);
    Some([chars.next()?, chars.next()?, chars.next()?])
}

fn is_list(ed: &Editor, b: BufferId) -> bool {
    let mode = ned_core::mode::named(ed, LIST_MODE);
    ed.buffers.get(b).is_some_and(|b| mode == Some(b.major))
}

fn row_buffer(ed: &Editor, list: BufferId, line: &Range<Pos>) -> Option<BufferId> {
    let b = ed.buffers.get(list)?;
    // Replacing the three mark columns can move the item's start past them.
    let item = b.items.get(b.items.at((line.start + 3).min(line.end))?)?;
    match item.target {
        Some(Target::Buffer(target)) => restore::live(ed, target),
        _ => None,
    }
}

/// Computes the new columns from this row's saved attributes so clearing a mark restores
/// the current-buffer dot and the modified flag it covered.
fn changed_mark(text: &Text, range: &Range<Pos>, row: &table::TableRow, mark: Mark) -> Option<String> {
    let old = mark_columns(text, range)?;
    let mut new = old;
    let plain = if row.current { '.' } else { ' ' };
    match mark {
        Mark::Kill => new[0] = 'D',
        Mark::Save => new[2] = 'S',
        Mark::Clear => {
            new[0] = plain;
            new[2] = if row.modified { '*' } else { ' ' };
        }
        Mark::ToggleKill if old[0] == 'D' => new[0] = plain,
        Mark::ToggleKill if old[2] != 'S' => new[0] = 'D',
        Mark::ToggleKill => {}
    }
    (old != new).then(|| new.iter().collect())
}

enum MarkRows {
    Current,
    Previous,
    All,
}

/// Restore item ranges after editing. Right gravity would move each start past the
/// replacement and the next unmark would miss the row.
fn mark_rows(cx: &mut Cx<'_>, inv: &Invocation, which: MarkRows, mark: Mark) -> CmdResult {
    let list = local_list(cx, inv.view, inv.buffer)?;
    let ed = cx.editor();
    ed.flush(list);
    if !is_list(ed, list) {
        return Err(CmdError::user(match which {
            MarkRows::Current | MarkRows::Previous => "No buffer on this line",
            MarkRows::All => "Not in the buffer list",
        }));
    }
    let b = ed
        .buffers
        .get(list)
        .ok_or_else(|| CmdError::user("No buffer list"))?;
    let text = b.text();
    let head = ed.views.get(inv.view).map_or(0, |v| v.sels.primary().head);
    let mut edits = Vec::new();
    let mut collect = |key, range: Range<Pos>, item: &ned_core::list::Item| {
        if let Some(row) = item
            .payload
            .as_ref()
            .and_then(|p| p.downcast_ref::<table::TableRow>())
            && let Some(columns) = changed_mark(text, &range, row, mark)
        {
            edits.push((key, range, columns));
        }
    };
    let next = match which {
        MarkRows::All => {
            for (key, range, item) in b.items.iter() {
                collect(key, range, item);
            }
            None
        }
        MarkRows::Current | MarkRows::Previous => {
            let line = text.line_of(head);
            let line = if matches!(which, MarkRows::Previous) {
                line.saturating_sub(1)
            } else {
                line
            };
            let range = text.line_range(line);
            let (key, item) = b
                .items
                .at(range.start)
                .and_then(|key| Some((key, b.items.get(key)?)))
                .filter(|(_, item)| matches!(item.target, Some(Target::Buffer(_))))
                .ok_or_else(|| CmdError::user("No buffer on this line"))?;
            collect(key, range.clone(), item);
            Some(match which {
                MarkRows::Previous => range.start,
                _ => text.line_range(line + 1).start,
            })
        }
    };
    if !edits.is_empty() {
        let mut tx = cx
            .edit_with(list, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .map_err(|e| CmdError::user(e.to_string()))?;
        for (_, range, columns) in &edits {
            tx.replace(range.start..range.start + columns.len(), columns)
                .map_err(|e| CmdError::user(e.to_string()))?;
        }
        let ed = cx.editor();
        ed.flush(list);
        if let Some(b) = ed.buffers.get_mut(list) {
            for (key, range, _) in edits {
                b.derived().items.set_range(key, range);
            }
        }
    }
    if let Some(at) = next
        && let Some(v) = cx.editor().views.get_mut(inv.view)
    {
        v.sels.set(v.sels.primary_index(), ned_text::Selection::at(at));
    }
    Ok(())
}

fn mark_kill(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    mark_rows(cx, inv, MarkRows::Current, Mark::Kill)
}

fn mark_save(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    mark_rows(cx, inv, MarkRows::Current, Mark::Save)
}

fn unmark(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    mark_rows(cx, inv, MarkRows::Current, Mark::Clear)
}

fn unmark_backward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    mark_rows(cx, inv, MarkRows::Previous, Mark::Clear)
}

fn unmark_all(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    mark_rows(cx, inv, MarkRows::All, Mark::Clear)
}

fn toggle_marks(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    mark_rows(cx, inv, MarkRows::All, Mark::ToggleKill)
}

async fn step_showing(core: AsyncCx, inv: Invocation, n: i64) -> CmdResult {
    let (list, key) = core.update(|cx| -> Result<_, CmdError> {
        let ed = cx.editor();
        if !is_list(ed, inv.buffer) {
            return Err(CmdError::user("Not in a buffer list"));
        }
        let (list, p) = grammar::point(cx, &inv).ok_or_else(|| CmdError::user("No item here"))?;
        let ed = cx.editor();
        let behavior = ned_core::list::behavior_of(ed, list);
        let items = &ed
            .buffers
            .get(list)
            .ok_or_else(|| CmdError::user("No item here"))?
            .items;
        let key = grammar::step_from(items, behavior.as_deref(), p, n)?;
        grammar::goto_item(cx, inv.view, list, key);
        Ok((list, key))
    })??;
    target::visit_item(&core, list, key, Visit::Preview).await
}

fn next_row(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    let n = inv.prefix.numeric();
    Box::pin(step_showing(core, inv, n))
}

fn previous_row(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    let n = inv.prefix.numeric().saturating_neg();
    Box::pin(step_showing(core, inv, n))
}

/// The marked rows of the list `list`: the buffers to save and those to kill, in list order.
fn marked(ed: &mut Editor, list: BufferId) -> (Vec<BufferId>, Vec<BufferId>) {
    ed.flush(list);
    let Some(b) = ed.buffers.get(list) else {
        return (Vec::new(), Vec::new());
    };
    let text = b.text();
    let (mut save, mut kill) = (Vec::new(), Vec::new());
    for (_, range, item) in b.items.iter() {
        let Some(Target::Buffer(target)) = item.target else {
            continue;
        };
        let line = text.line_range(text.line_of(range.start));
        let Some([kill_mark, _, save_mark]) = mark_columns(text, &line) else {
            continue;
        };
        if kill_mark != 'D' && save_mark != 'S' {
            continue;
        }
        let Some(target) = restore::live(ed, target) else {
            continue;
        };
        if save_mark == 'S' {
            save.push(target);
        }
        if kill_mark == 'D' {
            kill.push(target);
        }
    }
    (save, kill)
}

/// A row can carry both marks. Finish all saves before killing any buffers.
fn execute(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (list, (save_these, kill_these)) = core.update(|cx| {
            let list = local_list(cx, inv.view, inv.buffer)?;
            if !is_list(cx.editor(), list) {
                return Err(CmdError::user("Not in the buffer list"));
            }
            Ok((list, marked(cx.editor(), list)))
        })??;
        if save_these.is_empty() && kill_these.is_empty() {
            core.update(|cx| cx.editor().message("No buffer is marked"))?;
        }
        for buffer in save_these {
            // A waiting file has no edits. An earlier save can have let its recipe finish.
            if let Some(live) = core.read(|r| {
                let ed = r.editor();
                let id = restore::live(ed, buffer)?;
                restore::placeholder_file(ed.buffers.get(id)?)
                    .is_none()
                    .then_some(id)
            })? {
                save::save(&core, live, &inv.cancel).await?;
            }
        }
        let accepted = confirmed(&core, &inv, &kill_these).await?;
        core.update(|cx| close_buffers(cx, accepted))?;
        // The switcher export shares this mode but must refresh through its own provider.
        let own = core.read(|r| listed_for(r.editor(), list).is_some())?;
        if own {
            return core.update(|cx| fill_list(cx, list, Marks::Clear))?;
        }
        let provider = core.read(|r| r.editor().buffers.get(list).and_then(|b| b.provider.clone()))?;
        if let Some(provider) = provider {
            provider.refresh(core.clone(), list, Refresh::User).await?;
        }
        Ok(())
    })
}

fn list_mode(parent: ModeId, unit: UnitId) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(LIST_MODE),
        kind: ModeKind::Major,
        parent: Some(parent),
        extra_parents: Default::default(),
        lighter: None,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: unit,
        doc: Arc::from(
            "The buffer list (`\\[buffer.list]`): one row per buffer, marked with `\\<buffer-list>\\[buffer_list.mark_kill]`, `\\[buffer_list.mark_save]` and `\\[buffer_list.unmark]`, `\\[buffer_list.execute]` acting.",
        ),
    }
}

fn set_major_mode(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = match args.get(0) {
            Some(ArgValue::Text(name)) => Arc::clone(name),
            _ => read_major(&core, &inv).await?,
        };
        core.update(|cx| {
            let ed = cx.editor();
            let mode = ned_core::mode::named(ed, &name)
                .filter(|&mode| ned_core::mode::is_editing_major(ed, mode))
                .ok_or_else(|| CmdError::user(format!("No major mode named {name}")))?;
            activate::set_major(cx, inv.buffer, mode).map_err(CmdError::from)
        })?
    })
}

async fn read_major(core: &AsyncCx, inv: &Invocation) -> Result<Arc<str>, CmdError> {
    let (current, names) = core.read(|r| {
        let ed = r.editor();
        let current = ed
            .buffers
            .get(inv.buffer)
            .and_then(|b| ed.reg.modes.get(b.major))
            .map_or_else(|| Arc::from(""), |def| Arc::clone(&def.name));
        (current, ned_core::mode::editing_majors(ed))
    })?;
    let spec = ArgSpec::Choose {
        prompt: Arc::from("Major mode: "),
        source: SourceSpec::Static(Arc::from(names)),
    };
    match ask_with_default(core, Asker::of(inv), &spec, &current).await? {
        ArgValue::Text(name) if !name.is_empty() => Ok(name),
        _ => Ok(current),
    }
}

fn redetect(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    activate::redetect(cx, inv.buffer)
        .map(drop)
        .map_err(CmdError::from)
}

fn read_only_toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let buffer = ed
        .buffers
        .get_mut(inv.buffer)
        .ok_or_else(|| CmdError::user(ned_core::view::WINDOW_CLOSED))?;
    let on = match inv.prefix {
        Prefix::None => !buffer.flags.contains(BufferFlags::READ_ONLY),
        prefix => prefix.numeric() > 0,
    };
    if !on {
        save::check_editable(buffer)?;
    }
    buffer.set_read_only(on);
    ed.message(if on {
        "Read-Only mode enabled in current buffer"
    } else {
        "Read-Only mode disabled in current buffer"
    });
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "space.kill",
            "Kill a space, this frame's by default; its buffers stay.\n\n\
             The frames that show it show the space used last. With `space.buffers` set to `own`, it asks \
             first whether to kill the buffers only that space held.",
            Handler::Async(kill_space),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    choice::install_map_over_shared(reg, KILL_MODIFIED_MAP);
    reg.command(choice::answer(
        StaticPlace::States(&["question:unsaved-changes"]),
        KILL_SAVE,
        "In the question whether to kill a modified buffer (`buffer.kill`): save it, then kill it.",
    ))?;
    let commands = [
        (
            "buffer.kill",
            StaticPlace::Anywhere,
            "Kill a buffer (the current one by default), asking first when it is modified.",
            Handler::Async(kill),
        ),
        (
            "buffer.kill_current",
            StaticPlace::Anywhere,
            "Kill the current buffer, asking first when it is modified.",
            Handler::Async(kill_current),
        ),
        (
            "buffer.kill_others",
            StaticPlace::Anywhere,
            "Close buffers hidden from all windows, except those listed in `buffers.kill_others_keep`. Report which ones stayed open.",
            Handler::Async(kill_others),
        ),
        (
            "buffer.kill_matching",
            StaticPlace::Anywhere,
            "Kill the other buffers of chosen groups, kinds or visibilities whose names or files match.",
            Handler::Async(kill_matching),
        ),
        (
            "buffer.rename",
            StaticPlace::Anywhere,
            "Rename the selected buffer, terminal or agent in a list or switcher, or the current buffer. Clear the name to restore automatic naming.",
            Handler::Async(rename),
        ),
        (
            "buffer.list",
            StaticPlace::Anywhere,
            "Select the buffer list in another window (only file buffers with a prefix).",
            Handler::Sync(list),
        ),
        (
            "buffer.read_only_toggle",
            StaticPlace::Anywhere,
            "Make the buffer read-only, or writable again. Decrypted views and raw views of archive members and Git index entries stay read-only.",
            Handler::Sync(read_only_toggle),
        ),
        (
            "buffer_list.mark_kill",
            StaticPlace::Modes(&["buffer-list"]),
            "In the buffer list (`\\[buffer.list]`): mark the buffer on this line to be killed by \
             `\\<buffer-list>\\[buffer_list.execute]`.",
            Handler::Sync(mark_kill),
        ),
        (
            "buffer_list.mark_save",
            StaticPlace::Modes(&["buffer-list"]),
            "In the buffer list (`\\[buffer.list]`): mark the buffer on this line to be saved by `\\<buffer-list>\\[buffer_list.execute]`.",
            Handler::Sync(mark_save),
        ),
        (
            "buffer_list.unmark",
            StaticPlace::Modes(&["buffer-list"]),
            "In the buffer list (`\\[buffer.list]`): remove the marks of the buffer on this line.",
            Handler::Sync(unmark),
        ),
        (
            "buffer_list.unmark_backward",
            StaticPlace::Modes(&["buffer-list"]),
            "In the buffer list (`\\[buffer.list]`): move back one row and clear its deletion and save marks.",
            Handler::Sync(unmark_backward),
        ),
        (
            "buffer_list.unmark_all",
            StaticPlace::Modes(&["buffer-list"]),
            "In the buffer list (`\\[buffer.list]`): clear every deletion and save mark.",
            Handler::Sync(unmark_all),
        ),
        (
            "buffer_list.toggle_marks",
            StaticPlace::Modes(&["buffer-list"]),
            "In the buffer list (`\\[buffer.list]`): toggle deletion marks, leaving save-only rows alone.",
            Handler::Sync(toggle_marks),
        ),
        (
            "buffer_list.next",
            StaticPlace::Modes(&["buffer-list"]),
            "In the buffer list or exported buffer results, move to the next row and preview its buffer in another window.",
            Handler::Async(next_row),
        ),
        (
            "buffer_list.previous",
            StaticPlace::Modes(&["buffer-list"]),
            "In the buffer list or exported buffer results, move to the previous row and preview its buffer in another window.",
            Handler::Async(previous_row),
        ),
        (
            "buffer_list.execute",
            StaticPlace::Modes(&["buffer-list"]),
            "In the buffer list (`\\[buffer.list]`): save and kill the marked buffers.",
            Handler::Async(execute),
        ),
        (
            ned_core::help::SET_MAJOR,
            StaticPlace::Anywhere,
            "Set the buffer's major mode: the one named, or one read.",
            Handler::Async(set_major_mode),
        ),
        (
            "mode.redetect",
            StaticPlace::Anywhere,
            "Set the major mode the file name, interpreter or first line asks for again.",
            Handler::Sync(redetect),
        ),
    ];
    for (name, place, doc, handler) in commands {
        reg.command(CommandDef::at(place, name, doc, handler))?;
    }
    for (name, doc, prompt, handler) in [
        (
            "buffer.switch_other_window",
            "Show a buffer in another window and select it.",
            "Switch to buffer in other window: ",
            Handler::Sync(|cx, inv, args| show_other(cx, inv, args, Visit::Other)),
        ),
        (
            "buffer.display",
            "Show a buffer without changing the selected window.",
            "Display buffer: ",
            Handler::Sync(|cx, inv, args| show_other(cx, inv, args, Visit::Preview)),
        ),
    ] {
        reg.command(
            CommandDef::anywhere(name, doc, handler).with_args([ArgSpec::Buffer {
                prompt: Arc::from(prompt),
                must_exist: true,
            }]),
        )?;
    }
    install_options(reg)?;
    let parent = ned_core::mode::named(reg.editor(), "list").ok_or(RegisterError::Unknown {
        what: "mode",
        name: Arc::from("list"),
    })?;
    let unit = reg.unit();
    reg.mode(list_mode(parent, unit))?;
    reg.background("buffer_list.refresh", refresh_step);
    reg.on(event::Subscription {
        id: Default::default(),
        kind: EventKind::BufferRenamed,
        priority: 0,
        scope: event::Scope::Global,
        once: false,
        is_async: false,
        callback: ned_core::Callback::Rust(Rc::new(buffers_renamed)),
        owner: unit,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_keeps_a_tools_buffer_never_a_file_a_checker_reads() {
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let file = ed.create_buffer(BufferSpec::new("main.rs", BufferKind::File));
        let shell = ed.create_buffer(BufferSpec::new("p/shell", BufferKind::Special).tool(kind::TERMINAL));
        let keep = [Arc::from(RUNNING)];
        let kept =
            |b: BufferId, running: bool| protected(ed.buffers.get(b).expect("alive"), &keep, |_| running);
        assert!(kept(shell, true), "a running terminal");
        assert!(!kept(shell, false), "a terminal whose process ended");
        assert!(!kept(file, true), "a file whose checker runs");
    }
}
