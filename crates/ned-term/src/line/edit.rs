// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Edit the shell's command line in a prompt. Restored drafts stay local until accepted
//! for insertion without execution.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, FrameId, JobId, PromptId, ViewId};
use ned_core::command::args::{ArgSpec, ArgValue, Args, Initial};
use ned_core::command::invocation::Invocation;
use ned_core::command::{StaticPlace, cancellable};
use ned_core::keymap::layer::{self, LayerDef, LayerWhen};
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::prompt::history::{HistoryView, ViewFn};
use ned_core::prompt::{self, Asker};
use ned_core::redisplay::modeline::{RUNNING_SHOWN_AFTER, RunningActivity};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{PendingMenuInput, waits};
use ned_core::shell::SHELL_HISTORY;
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler};
use ned_display::TermState;
use ned_text::{SelectionSet, Text};
use ned_vt::{ScreenPoint, TerminalBackend};

use super::input::{self, Input, settled_input_start};
use super::mirror::{self, Mirror, Parts};
use super::place::{self, Rows, TabStyle};
use crate::bypass::text_arg;
use crate::copy_model::Model;
use crate::shell_integration::Prompt;
use crate::text::{self, TermText};
use crate::{api, copy, manager, shell_integration, state};

pub(crate) const INPUT_MAP: &str = "terminal-line-edit";

const NO_INTEGRATION: &str = "This shell runs without ned's integration of its line (cmd, ssh or a nested shell). \
    Edit at the shell prompt or open a local terminal with terminal.shell_integration on.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    End,
    Insert,
    Append,
    Replace,
}

fn entry_of(args: &Args) -> Result<Entry, CmdError> {
    match text_arg(args, 0).as_deref() {
        None => Ok(Entry::End),
        Some("insert") => Ok(Entry::Insert),
        Some("append") => Ok(Entry::Append),
        Some("replace") => Ok(Entry::Replace),
        Some(other) => Err(CmdError::user(format!(
            "terminal.edit_input takes insert, append or replace, not {other}"
        ))),
    }
}

/// Read point, region and input rows under one lock because a resize can move them.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Spot {
    rows: Rows,
    head: ScreenPoint,
    /// The region's first cell and the cell after it.
    region: Option<(ScreenPoint, ScreenPoint)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Point {
    /// Trust the shell's reported cursor even if the screen still shows an older line.
    Cursor,
    Screen(Option<Spot>),
}

/// Fish can confirm a restore before its repaint reaches the grid. Keep the indentation
/// from before the edit for the next opening of that same line.
struct RestoredRows {
    job: JobId,
    text: String,
    rows: Rows,
}

impl RestoredRows {
    fn remember(ed: &mut Editor, b: BufferId, job: JobId, text: String, point: Point) {
        if text.contains('\n')
            && let Point::Screen(Some(spot)) = point
            && let Some(buf) = ed.buffers.get_mut(b)
        {
            buf.ext.insert(Self {
                job,
                text,
                rows: spot.rows,
            });
        }
    }

    fn apply(self, job: JobId, text: &str, rows: &mut Rows) {
        if self.job == job
            && self.text == text
            && self.rows.start == rows.start
            && self.rows.cols == rows.cols
            && self.rows.blanks.len() >= rows.blanks.len()
        {
            *rows = self.rows;
        }
    }
}

impl Spot {
    /// Read both ends before testing whether the region is empty.
    fn read(text: &TermText, base: &Text, sels: &SelectionSet, model: Option<&Model>) -> Option<Spot> {
        text.with_engine(base, |vt, place| {
            let (head, mark) = model.and_then(|m| m.primary_cells(vt)).or_else(|| {
                let place = place?;
                let at = |pos| copy::cell(base, &place, pos, vt.size().cols);
                let primary = sels.primary();
                let mark = match primary.mark {
                    Some(mark) if sels.region.is_active() => Some(at(mark)?),
                    _ => None,
                };
                Some((at(primary.head)?, mark))
            })?;
            let region = mark.map(|m| (m.min(head), m.max(head)));
            let last = region.map_or(head.row, |(_, end)| end.row);
            Some(Spot {
                rows: Rows::read(vt, last)?,
                head,
                region,
            })
        })
    }
}

fn point(cx: &mut Cx<'_>, b: BufferId, view: ViewId) -> Point {
    let ed = cx.editor();
    if state::of(ed, b) != Some(TermState::Copy) {
        return Point::Screen(None);
    }
    ed.flush(b);
    let (model, follows) = copy::point_track(ed, b, view);
    if follows {
        return Point::Cursor;
    }
    let spot = text::of(ed, b).and_then(|text| {
        let base = ed.buffers.get(b)?.text();
        let sels = &ed.views.get(view).filter(|v| v.buffer == b)?.sels;
        Spot::read(&text, base, sels, model)
    });
    Point::Screen(spot)
}

fn split(line: &str, at: usize) -> Parts {
    let byte = line.char_indices().nth(at).map_or(line.len(), |(i, _)| i);
    (line[..byte].to_owned(), line[byte..].to_owned())
}

fn without(line: &str, range: Range<usize>) -> String {
    line.chars()
        .enumerate()
        .filter(|(i, _)| !range.contains(i))
        .map(|(_, c)| c)
        .collect()
}

/// All offsets count characters. Off the input line, fall back to the shell's cursor.
fn draft_of(
    line: &str,
    cursor: usize,
    entry: Entry,
    head: Option<usize>,
    region: Option<Range<usize>>,
) -> Parts {
    let len = line.chars().count();
    match (entry, head) {
        (Entry::End, _) => split(line, len),
        (_, None) => split(line, cursor.min(len)),
        (Entry::Insert, Some(head)) => split(line, head),
        (Entry::Append, Some(head)) => split(line, (head + 1).min(len)),
        (Entry::Replace, Some(head)) => {
            let range = region
                .filter(|r| !r.is_empty())
                .unwrap_or(head..(head + 1).min(len));
            split(&without(line, range.clone()), range.start)
        }
    }
}

fn opening_draft(input: &Input, entry: Entry, point: &Point, tabs: TabStyle) -> Parts {
    let spot = match point {
        Point::Cursor => return draft_of(&input.text, input.cursor, entry, Some(input.cursor), None),
        Point::Screen(spot) => spot,
    };
    let at = |spot: &Spot, cell| place::offset_at(&input.text, &spot.rows, cell, tabs);
    let head = spot.as_ref().and_then(|spot| at(spot, spot.head));
    let region = spot.as_ref().and_then(|spot| {
        let (from, to) = spot.region?;
        Some(at(spot, from).unwrap_or(0)..at(spot, to)?)
    });
    draft_of(&input.text, input.cursor, entry, head, region)
}

struct Editing {
    prompt: PromptId,
    term: Arc<crate::record::TerminalShared>,
    last: Parts,
    mirror: Rc<RefCell<Mirror>>,
    /// Completion aborts the prompt but keeps the draft for the shell.
    handed: bool,
}

#[derive(Default)]
struct Edits(Vec<Editing>);

fn edit_mut(ed: &mut Editor, id: PromptId) -> Option<&mut Editing> {
    ed.ext.get_mut::<Edits>()?.0.iter_mut().find(|e| e.prompt == id)
}

fn draft_bounds(start: usize, head: usize, len: usize) -> (usize, usize) {
    let start = start.min(len);
    (start, head.clamp(start, len))
}

fn parts_of(ed: &mut Editor, id: PromptId) -> Option<Parts> {
    let (buffer, view) = ed.prompts.get(id).map(|p| (p.buffer, p.view))?;
    ed.flush(buffer);
    let start = prompt::buffer::input_start(ed, view)?;
    let head = ed.views.get(view)?.sels.primary().head;
    let text = ed.buffers.get(buffer)?.text();
    let (start, head) = draft_bounds(start, head, text.len());
    Some((
        text.slice(start..head).to_string(),
        text.slice(head..text.len()).to_string(),
    ))
}

fn history_view(shell: Arc<[Arc<str>]>) -> HistoryView {
    let view: Rc<ViewFn> = Rc::new(move |stored| {
        let mut seen: HashSet<Arc<str>> = HashSet::new();
        shell
            .iter()
            .cloned()
            .chain(stored.iter().map(|entry| Arc::clone(&entry.value)))
            .filter(|entry| seen.insert(Arc::clone(entry)))
            .collect()
    });
    HistoryView(view)
}

/// Keep the cursor as well as the text. The PTY can still contain an older preview.
#[derive(Clone)]
pub(crate) struct PendingEdit {
    prompt: Prompt,
    original: Parts,
    draft: Parts,
    /// Programmatic writes need not advance the terminal's user typing counter.
    pub(crate) superseded: bool,
}

impl PendingEdit {
    pub(crate) fn blocks_submission(&self, term: &crate::record::TerminalShared) -> bool {
        self.prompt.same_command(Prompt::of(term))
    }

    fn current(&self, prompt: Prompt) -> bool {
        !self.superseded && self.prompt == prompt
    }
}

/// Printable input saved when the shell never supplied a line to edit.
#[derive(Default)]
struct TypeAhead(String);

fn begin(
    cx: &mut Cx<'_>,
    frame: FrameId,
    b: BufferId,
    input: &Input,
    edit: &PendingEdit,
    recovering: bool,
) -> Option<PromptId> {
    let ed = cx.editor();
    let id = prompt::buffer::innermost(ed, frame)?;
    let (buffer, view) = ed.prompts.get(id).map(|p| (p.buffer, p.view))?;
    ed.flush(buffer);
    let start = prompt::buffer::input_start(ed, view)?;
    let draft = &edit.draft;
    if let Some(v) = ed.views.get_mut(view) {
        v.sels = SelectionSet::new(start + draft.0.len());
    }
    let mut saved = Vec::new();
    if let Some(keys) = ed.buffers.get_mut(b)?.ext.remove::<TypeAhead>() {
        saved.push(Arc::from(keys.0));
    }
    // New typing takes precedence. The unsent line is still available via history_next.
    if let Some(older) = &manager::entry(ed, b)?.pending_edit
        && !older.current(edit.prompt)
    {
        saved.push(Arc::from(format!("{}{}", older.draft.0, older.draft.1)));
    }
    let future: Rc<[Arc<str>]> = saved.into();
    let history = input.history.clone();
    if history.ignore_space {
        // Decide from the submitted line, which can differ from the opening draft.
        prompt::buffer::set_history_adds(ed, id, false);
    }
    prompt::buffer::defer_history(
        ed,
        id,
        Rc::new(move |core| {
            let history = history.clone();
            let future = Rc::clone(&future);
            Box::pin(async move {
                let shell = history.load(&core).await.ok_or_else(|| {
                    CmdError::user("The shell did not supply its history. Your input is unchanged.")
                })?;
                Ok((history_view(shell), future))
            })
        }),
    );
    let term = manager::terminal(ed, b)?;
    // A recovered draft is local until the user edits or accepts it.
    let shown = if recovering {
        draft.clone()
    } else {
        edit.original.clone()
    };
    let mirror = Mirror::new(shown, edit.prompt);
    ed.ext.get_or_default::<Edits>().0.push(Editing {
        prompt: id,
        term: Arc::clone(&term),
        last: draft.clone(),
        mirror: Rc::clone(&mirror),
        handed: false,
    });
    mirror::show(cx, term, &mirror, draft.clone());
    Some(id)
}

fn finish(ed: &mut Editor, id: PromptId) -> Option<Editing> {
    let edits = &mut ed.ext.get_mut::<Edits>()?.0;
    let at = edits.iter().position(|e| e.prompt == id)?;
    Some(edits.remove(at))
}

async fn ask(
    core: &AsyncCx,
    inv: &Invocation,
    input: &Input,
    edit: &PendingEdit,
    recovering: bool,
    keys: Rc<PendingMenuInput>,
) -> (Result<ArgValue, CmdError>, Option<Editing>) {
    let spec = ArgSpec::Text {
        prompt: Arc::from(if recovering {
            "Review unsent input: "
        } else {
            "Edit input: "
        }),
        history: Some(Arc::from(SHELL_HISTORY)),
        initial: Initial::Text(Arc::from(format!("{}{}", edit.draft.0, edit.draft.1))),
    };
    let mut asking = pin!(prompt::ask(core, Asker::of(inv), &spec, None));
    // The first poll opens the prompt. Release early keys only to its keymap.
    if let Poll::Ready(answer) = futures_util::poll!(asking.as_mut()) {
        return (answer, None);
    }
    let id = core
        .update(|cx| begin(cx, inv.frame, inv.buffer, input, edit, recovering))
        .ok()
        .flatten();
    if id.is_some() {
        keys.opened();
    }
    drop(keys);
    let answer = asking.await;
    let editing = id.and_then(|id| core.update(|cx| finish(cx.editor(), id)).ok().flatten());
    (answer, editing)
}

fn to_char(cx: &mut Cx<'_>, b: BufferId) -> CmdResult {
    if state::of(cx.editor(), b) == Some(TermState::Copy) {
        state::set(cx, b, TermState::Char)?;
    }
    Ok(())
}

fn unintegrated(cx: &mut Cx<'_>, b: BufferId) -> CmdResult {
    to_char(cx, b)?;
    cx.editor().message(NO_INTEGRATION);
    Ok(())
}

async fn in_command(core: &AsyncCx, b: BufferId, err: CmdError) -> CmdResult {
    let term = core.read(|r| manager::live(r.editor(), b))??;
    let own_line = input::foreground_reads_line(core, b).await?;
    core.read(|r| manager::buffer_of(r.editor(), &term))?
        .ok_or(CmdError::Cancelled)?;
    core.update(|cx| match state::of(cx.editor(), b) {
        _ if own_line => unintegrated(cx, b),
        Some(TermState::Copy) => to_char(cx, b),
        _ => Err(err),
    })?
}

/// An unconfirmed prompt cannot safely mirror changes into the PTY.
async fn edit_restored(core: &AsyncCx, inv: &Invocation, job: JobId, line: Arc<str>) -> CmdResult {
    let spec = ArgSpec::Text {
        prompt: Arc::from("Insert saved command without running: "),
        history: None,
        initial: Initial::Text(line),
    };
    let ArgValue::Text(line) = prompt::ask(core, Asker::of(inv), &spec, None).await? else {
        return Err(CmdError::user("The prompt reads a command line"));
    };
    if line.contains(char::is_control) {
        return Err(CmdError::user(
            "The draft must be a single line without control characters",
        ));
    }
    let b = inv.buffer;
    let marked = core.read(|r| manager::entry(r.editor(), b).is_some_and(|entry| entry.marked))?;
    manager::insert_draft(core, b, job, marked, Some(line)).await?;
    core.update(|cx| to_char(cx, b))?
}

fn edit_input(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let b = inv.buffer;
        let entry = entry_of(&args)?;
        if core.read(|r| manager::has_draft(r.editor(), b))? {
            crate::api::prompt_shell(&core, b, &inv.cancel).await?;
        }
        if let Some((job, line)) = core.update(|cx| manager::edit_draft(cx.editor(), b))? {
            return edit_restored(&core, &inv, job, line).await;
        }
        // Reserve type-ahead before waiting for this terminal's write turn.
        let keys = core.update(|cx| PendingMenuInput::begin(cx, &inv))?;
        let writes = manager::Writes::begin(&core, b).await?;
        let result = edit_line(&core, &inv, entry, &writes, keys).await;
        core.update(|cx| writes.end(cx.editor()))?;
        result
    })
}

enum Opening {
    Line(Point, Input),
    Foreground(CmdError),
    Unintegrated,
}

/// Typing that starts after the wait appears can supersede the request. The terminal's
/// write turn delays delivery, so check queued as well as delivered input.
async fn read_line(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: Prompt,
    keys: &PendingMenuInput,
) -> Result<Opening, CmdError> {
    let b = inv.buffer;
    let (generation, state, _notice) = core.update(|cx| {
        let stop = inv.cancel.clone();
        let key = waits::key(cx.editor(), inv.view);
        let id = waits::push(
            cx,
            waits::Wait {
                frame: Some(inv.frame),
                source: "terminal.edit_input",
                text: Some("Waiting for the shell's command line".into()),
                key,
                ended: Rc::new(move |_, _| {
                    stop.cancel();
                    true
                }),
            },
        );
        let guard = waits::EntryGuard::new(cx, move |cx| waits::leave(cx, id));
        (cx.editor().input_generation(), state::of(cx.editor(), b), guard)
    })?;
    let check = || {
        inv.cancel.check()?;
        core.read(|r| {
            let ed = r.editor();
            let entry = manager::entry(ed, b).ok_or(CmdError::Cancelled)?;
            if ed.input_generation() != generation
                || ed.focused_frame() != Some(inv.frame)
                || ed.focused_view(inv.frame) != Some(inv.view)
                || ed.views.get(inv.view).is_none_or(|view| view.buffer != b)
                || state::of(ed, b) != state
                || entry.input_waiting()
            {
                return Err(CmdError::Cancelled);
            }
            prompt.check(&entry.shared)
        })?
    };
    let read = async {
        if let Err(err) = settled_input_start(core, b).await {
            if core.read(|r| input::runs_command(r.editor(), b))? {
                return Ok(Opening::Foreground(err));
            }
            return Err(err);
        }
        check()?;
        let point = core.update(|cx| point(cx, b, inv.view))?;
        match input::current(core, b).await? {
            Some(input) => Ok(Opening::Line(point, input)),
            None => Ok(Opening::Unintegrated),
        }
    };
    let mut read = pin!(cancellable(
        &inv.cancel,
        shell_integration::while_current(check, read)
    ));
    tokio::select! {
        biased;
        result = &mut read => result?,
        () = core.services().clock.sleep(RUNNING_SHOWN_AFTER) => {
            // Once typing starts, releasing the keyboard would send only the suffix to the shell.
            let _open = if keys.has_key_input() { None } else { core.open_lane() };
            read.await?
        }
    }
}

/// One turn in the terminal's queue covers the report, all previews and the handover.
async fn edit_line(
    core: &AsyncCx,
    inv: &Invocation,
    entry: Entry,
    writes: &manager::Writes,
    keys: Rc<PendingMenuInput>,
) -> CmdResult {
    let b = inv.buffer;
    let term = core.read(|r| manager::live(r.editor(), b))??;
    let prompt = Prompt::of(&term);
    let (mut point, input) = match read_line(core, inv, prompt, &keys).await {
        Ok(Opening::Line(point, input)) => (point, input),
        Ok(Opening::Foreground(err)) => {
            let result = in_command(core, b, err).await;
            keys.resume_text();
            return result;
        }
        Ok(Opening::Unintegrated) => {
            core.update(|cx| unintegrated(cx, b))??;
            keys.resume_text();
            return Ok(());
        }
        Err(err) => {
            let text = keys.typed_text();
            if !text.is_empty() {
                core.update(|cx| {
                    if let Some(buf) = cx.editor().buffers.get_mut(b) {
                        buf.ext.get_or_default::<TypeAhead>().0.push_str(&text);
                    }
                })?;
            }
            return Err(err);
        }
    };
    inv.cancel.check()?;
    core.read(|r| writes.buffer(r.editor()))??;
    let (tabs, pending) = core.update(|cx| {
        let ed = cx.editor();
        let saved = ed
            .buffers
            .get_mut(b)
            .and_then(|buf| buf.ext.remove::<RestoredRows>());
        if let (Some(saved), Point::Screen(Some(spot))) = (saved, &mut point) {
            saved.apply(term.job(), &input.text, &mut spot.rows);
        }
        let tabs = api::with_shell_program(ed, b, TabStyle::of).unwrap_or(TabStyle::Spill);
        let pending = manager::entry(ed, b).and_then(|e| e.pending_edit.clone());
        (tabs, pending)
    })?;
    let reviewing = pending.as_ref().is_some_and(|p| p.blocks_submission(&term));
    let recovering = pending.as_ref().is_some_and(|p| p.current(prompt));
    let mut edit = pending.filter(|_| recovering).unwrap_or_else(|| PendingEdit {
        prompt,
        original: split(&input.text, input.cursor),
        draft: opening_draft(&input, entry, &point, tabs),
        superseded: false,
    });
    let (answer, editing) = ask(core, inv, &input, &edit, recovering, keys).await;
    if let Some(editing) = &editing {
        mirror::stop(&editing.mirror);
    }
    let action = match (answer, editing) {
        (Ok(ArgValue::Text(line)), editing) => {
            if input.history.ignore_space && !line.starts_with(' ') {
                core.update(|cx| prompt::history::add(cx, SHELL_HISTORY, &line))?;
            }
            // Submission returns all the text. Retain the last editing position for recovery.
            edit.draft = split(&line, editing.map_or(usize::MAX, |e| e.last.0.chars().count()));
            Handover::Submit(line)
        }
        (Ok(_), _) => return Err(CmdError::user("The prompt reads a command line")),
        (Err(_), Some(editing)) if editing.handed => {
            edit.draft = editing.last;
            Handover::Complete
        }
        (Err(err), Some(editing)) if reviewing || editing.mirror.borrow().needs_restore => {
            edit.draft.clone_from(&edit.original);
            if tabs == TabStyle::Symbol && !recovering {
                core.update(|cx| {
                    RestoredRows::remember(cx.editor(), b, term.job(), input.text, point);
                })?;
            }
            Handover::Restore(err)
        }
        (Err(err), _) => return Err(err),
    };
    hand_over(core, inv, writes, edit, action).await
}

enum Handover {
    Submit(Arc<str>),
    Complete,
    Restore(CmdError),
}

async fn hand_over(
    core: &AsyncCx,
    inv: &Invocation,
    writes: &manager::Writes,
    mut edit: PendingEdit,
    action: Handover,
) -> CmdResult {
    let b = inv.buffer;
    // The quit that ended the prompt must not cancel restoring its original line.
    let cancel = if matches!(action, Handover::Restore(_)) {
        CancelToken::quit_scoped(&core.services().interrupt.quit)
    } else {
        inv.cancel.clone()
    };
    let keys = core.update(|cx| PendingMenuInput::reserve(cx, inv.id, cancel.clone()))?;
    let _notice = RunningActivity::begin_for(
        core,
        "terminal.edit_input",
        "Waiting for the shell to confirm the command line".into(),
        Some(&cancel),
    )?;
    let result = async {
        core.read(|r| writes.buffer(r.editor()))??;
        let term = core.read(|r| manager::live(r.editor(), b))??;
        edit.prompt.check(&term)?;
        let (before, after) = &edit.draft;
        match &action {
            Handover::Submit(line) => shell_integration::replace_line(core, b, line, &cancel).await,
            Handover::Complete => input::complete(core, b, before, after, &cancel).await,
            Handover::Restore(_) => shell_integration::set_line(core, b, before, after, &cancel).await,
        }
    }
    .await;
    core.update(|cx| {
        let b = writes.buffer(cx.editor())?;
        let entry = manager::entry_mut(cx.editor(), b).ok_or(CmdError::Cancelled)?;
        if let Err(err) = result {
            // Replaying these keys in copy mode would turn letters into commands.
            edit.draft.0.push_str(&keys.typed_text());
            entry.pending_edit = Some(edit);
            writes.leave_draft(cx.editor());
            ned_core::command::kbd_macro::stop_replay(cx);
            return Err(err);
        }
        entry.pending_edit = None;
        keys.opened();
        match action {
            Handover::Restore(err) => Err(err),
            _ => to_char(cx, b),
        }
    })?
}

fn line_to_shell(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let not_here = || CmdError::user("Not in a terminal's line editor (`terminal.edit_input`)");
    // The invocation does not identify the prompt window. The innermost prompt has the keys.
    let id = ed
        .focused_frame()
        .and_then(|frame| prompt::buffer::innermost(ed, frame))
        .ok_or_else(not_here)?;
    let parts = parts_of(ed, id);
    let editing = edit_mut(ed, id).ok_or_else(not_here)?;
    editing.handed = true;
    if let Some(parts) = parts {
        editing.last = parts;
    }
    prompt::buffer::abort_innermost(cx);
    Ok(())
}

fn command_post(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let Some(prompts) = ed
        .ext
        .get::<Edits>()
        .map(|edits| edits.0.iter().map(|e| e.prompt).collect::<Vec<_>>())
    else {
        return Ok(Value::Nil);
    };
    for id in prompts {
        let Some(parts) = parts_of(cx.editor(), id) else {
            continue;
        };
        let shown = edit_mut(cx.editor(), id).map(|editing| {
            editing.last.clone_from(&parts);
            (Arc::clone(&editing.term), Rc::clone(&editing.mirror))
        });
        if let Some((term, mirror)) = shown {
            mirror::show(cx, term, &mirror, parts);
        }
    }
    Ok(Value::Nil)
}

fn in_line_editor(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    let (Some(edits), Some(id)) = (
        ed.ext.get::<Edits>(),
        k.view().and_then(|view| prompt::buffer::of_view(ed, view)),
    ) else {
        return false;
    };
    edits.0.iter().any(|e| e.prompt == id)
}

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::at(
        StaticPlace::Modes(&[state::TERM_MODE]),
        "terminal.edit_input",
        "In a terminal (`terminal.switch`): edit the shell's command line in a prompt. \
         \\<prompt>\\[prompt.submit] runs it, \\<prompt>\\[prompt.abort] restores it and \
         \\<terminal-line-edit>\\[terminal.line_to_shell] hands it to the shell's completion. \
         The insert keys open it at copy state's point. Without integration, the shell keeps its keys. \
         If a restored command still awaits a prompt, edit the saved draft here instead. \
         \\<prompt>\\[prompt.submit] inserts that draft without running it.",
        Handler::Async(edit_input),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&[INPUT_MAP]),
        "terminal.line_to_shell",
        "In the terminal input prompt (`terminal.edit_input`, \\<terminal-line-edit>\\[terminal.line_to_shell]): hand the line to the shell, not run, \
         give it the keys and send it a TAB, for its own completion.",
        Handler::Sync(line_to_shell),
    ))?;
    let keymap = map::define(
        reg,
        INPUT_MAP,
        Some(Arc::from(
            "The terminal input prompt (`terminal.edit_input`), over its modal state: the hand-over to the \
             shell's completion.",
        )),
        None,
    )?;
    layer::register(
        reg,
        LayerDef {
            name: Arc::from(INPUT_MAP),
            // Above the state's layer so the line editor's completion binding wins in either state.
            priority: layer::priority::STATE + 1,
            keymap,
            when: LayerWhen::When(Predicate::Key(in_line_editor)),
            owner: Default::default(),
            registered: 0,
        },
    )?;
    crate::on_command_post(reg, Rc::new(command_post));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::mirror::tests::parts;

    #[test]
    fn fish_can_confirm_a_restore_before_it_repaints_the_second_row() {
        let input = Input {
            text: "for i in 1\necho $i\nend".to_owned(),
            ..Input::default()
        };
        let job = JobId::default();
        let drawn = Rows {
            start: ScreenPoint { row: 0, col: 2 },
            cols: 20,
            blanks: vec![6],
        };
        let saved = || RestoredRows {
            job,
            text: input.text.clone(),
            rows: drawn.clone(),
        };
        // The one-line draft left a blank second row.
        let mut rows = Rows {
            blanks: vec![20],
            ..drawn.clone()
        };
        saved().apply(job, "another line", &mut rows);
        assert_eq!(rows.blanks, [20]);
        rows.cols = 40;
        saved().apply(job, &input.text, &mut rows);
        assert_eq!(rows.blanks, [20]);
        rows.cols = 20;
        saved().apply(job, &input.text, &mut rows);
        let point = Point::Screen(Some(Spot {
            rows,
            head: ScreenPoint { row: 1, col: 11 },
            region: None,
        }));
        assert_eq!(
            opening_draft(&input, Entry::Insert, &point, TabStyle::Symbol),
            parts("for i in 1\necho ", "$i\nend")
        );
    }
}
