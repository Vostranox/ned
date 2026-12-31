// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Per-window jump history. Capture the origin before argument prompts can preview a move.
//! Only the enclosing navigation counts. Its destination window owns the return jump.
//! Left gravity keeps a jump before text inserted at its position.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use rustc_hash::FxHashSet;

use ned_base::{AnchorId, BufferId, ErrorKind, FrameId, InvocationId, Kinded, Pos, ViewId};
use ned_text::{Gravity, Selection};

use super::ops;
use super::view::{Dedication, ViewRole};
use crate::command::def::{CmdResult, CommandDef};
use crate::command::dispatch::{self, InvocationObserver};
use crate::command::invocation::{Invocation, InvokeOrigin};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::option::{OptType, OptValue};
use crate::prompt::launch;
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

crate::declare_options! {
    /// The most places a window's jump history keeps each way; 0 keeps none.
    pub HISTORY_LENGTH: i64 = "jump.history_length", default 100, scopes GLOBAL,
        type OptType::Int { min: 0, max: i64::MAX }, apply apply_limit;
    /// The navigation commands the jump history records.
    /// Run from a window, one records the place it started from in the window where it ends, so
    /// `jump.back` returns there. A name no command has yet counts once its command is defined.
    pub COMMANDS: Names = "jump.commands", default Names::navigation(), scopes GLOBAL;
    /// Whether a session keeps the windows' jump histories: on (the default), `session.save` records each
    /// window's back and forward places and a restore gives them back, so `jump.back` returns across a
    /// restart. Off, a restored window starts with none.
    pub SESSION_HISTORY: bool = "session.jump_history", default true, scopes GLOBAL, flags PERSIST,
        example false;
}

const NAVIGATION: &[&str] = &[
    "move.group_out",
    "move.group_in",
    "move.expression_forward",
    "move.expression_backward",
    "move.match_pair",
    "move.buffer_start",
    "move.buffer_end",
    "move.definition_start",
    "move.definition_end",
    "move.paragraph_forward",
    "move.paragraph_backward",
    "goto.line",
    "view.half_page_up",
    "view.half_page_down",
    "view.page_down",
    "view.page_up",
    "jump.line",
    "jump.char_timer",
    "symbol.definition",
    "symbol.references",
    "symbol.definition_other_window",
    "symbol.declaration",
    "symbol.implementation",
    "symbol.type_definition",
    "symbol.search",
    "symbol.pick_project",
    "outline.pick",
    "mark.pick",
    "mark.pick_global",
    "lsp.diagnostics_pick",
    "lsp.call_hierarchy",
    "lsp.type_hierarchy",
    "grep.here",
    "grep.project",
    "git.visit",
    "git.visit_other",
    "git.visit_worktree",
    "git.show_commit",
    "git.stash_show",
    "git.request_pull",
    "git.log",
    "git.log_file",
    "git.log_line",
    "git.stash_pick",
    "git.status_pick",
    "git.switch_repo",
    "git.find_file",
    "git.blame_visit",
    "git.blame_show_commit",
    "git.blob_visit_file",
    "git.rebase_show_commit",
    "file.find",
    "file.find_at_point",
    "project.find_file",
    "file.recent",
    "file.find_here",
    "file.find_project",
    "file.locate",
    "buffer.next",
    "buffer.previous",
    "buffer.switch",
    "pin.list",
    "pin.jump",
    "dir.zoxide",
    "dir.jump_dwim",
    "help.search",
];

fn is_lookup(name: &str) -> bool {
    matches!(
        name,
        "symbol.definition"
            | "symbol.definition_other_window"
            | "symbol.declaration"
            | "symbol.implementation"
            | "symbol.type_definition"
            | "symbol.references"
            | "symbol.search"
            | "symbol.pick_project"
            | "lsp.call_hierarchy"
            | "lsp.type_hierarchy"
            | "file.find_at_point"
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct Names(Rc<[Value]>);

impl Names {
    fn navigation() -> Names {
        Names(
            NAVIGATION
                .iter()
                .map(|name| Value::Str(Arc::from(*name)))
                .collect(),
        )
    }
}

impl OptValue for Names {
    /// The store already checked the strings. Avoid walking the list on every invocation.
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::List(items) => Some(Names(Rc::clone(items))),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        Value::List(Rc::clone(&self.0))
    }

    fn opt_type() -> OptType {
        OptType::List(Box::new(OptType::Str))
    }
}

#[derive(Debug, Default)]
struct Listed {
    /// The list the set was built from, held so that its address cannot name another list later.
    from: Option<Names>,
    names: FxHashSet<Arc<str>>,
}

impl Listed {
    fn contains(&mut self, names: Names, name: &str) -> bool {
        if !self
            .from
            .as_ref()
            .is_some_and(|from| Rc::ptr_eq(&from.0, &names.0))
        {
            self.names = names
                .0
                .iter()
                .filter_map(|item| match item {
                    Value::Str(name) => Some(Arc::clone(name)),
                    _ => None,
                })
                .collect();
            self.from = Some(names);
        }
        self.names.contains(name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum JumpError {
    #[error("no such window")]
    NoWindow,
    #[error("No earlier jump")]
    NoEarlier,
    #[error("No later jump")]
    NoLater,
    #[error("Cannot switch buffers in a dedicated window")]
    Dedicated,
}

impl Kinded for JumpError {
    fn kind(&self) -> ErrorKind {
        match self {
            JumpError::NoWindow | JumpError::NoEarlier | JumpError::NoLater => ErrorKind::NotFound,
            JumpError::Dedicated => ErrorKind::Conflict,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    buffer: BufferId,
    anchor: AnchorId,
    /// For a lookup, the window that held this place. It may have closed since.
    lookup: Option<ViewId>,
    /// Byte offset in the recorded text, until the buffer holds that text
    /// ([`text_pending`](crate::session::restore::text_pending)).
    recorded: Option<Pos>,
}

/// One window's places, newest first.
#[derive(Debug, Default)]
struct History {
    back: VecDeque<Entry>,
    forward: VecDeque<Entry>,
}

#[derive(Clone, Copy, Debug)]
struct Open {
    inv: InvocationId,
    depth: usize,
    /// The destination may open after the command returns.
    deferred: Option<InvocationId>,
    origin: Entry,
    frame: FrameId,
    /// Follow a window selected by the command, even if the user later selects another.
    view: ViewId,
    selected: Option<ViewId>,
    /// After intervening input, only a change during the poll belongs to this command.
    resumed: Place,
    moved: bool,
}

#[derive(Debug, Default)]
struct JumpHistories {
    histories: HashMap<ViewId, History>,
    listed: Listed,
    /// An asynchronous picker can stay open while its prompt runs other invocations.
    open: Vec<Open>,
    /// Completed commands waiting for their destination's input gate.
    deferred: HashMap<InvocationId, Entry>,
    /// The origin of the incremental search in progress, kept while it is suspended or restarted.
    search: Option<Entry>,
}

impl JumpHistories {
    fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.histories
            .values()
            .flat_map(|h| h.back.iter().chain(&h.forward))
            .chain(self.open.iter().map(|o| &o.origin))
            .chain(self.deferred.values())
            .chain(&self.search)
    }

    fn entries_mut(&mut self) -> impl Iterator<Item = &mut Entry> {
        self.histories
            .values_mut()
            .flat_map(|h| h.back.iter_mut().chain(&mut h.forward))
            .chain(self.open.iter_mut().map(|o| &mut o.origin))
            .chain(self.deferred.values_mut())
            .chain(&mut self.search)
    }
}

fn table(ed: &Editor) -> Option<&JumpHistories> {
    ed.ext.get::<JumpHistories>()
}

fn table_mut(ed: &mut Editor) -> &mut JumpHistories {
    ed.ext.get_or_default::<JumpHistories>()
}

/// A list can refresh while a jump is pending or while another buffer is shown.
pub(super) fn points(ed: &Editor, buffer: BufferId) -> impl Iterator<Item = (AnchorId, Pos)> {
    let anchors = ed.buffers.get(buffer).map(|b| b.anchors());
    table(ed)
        .into_iter()
        .flat_map(JumpHistories::entries)
        .filter(move |entry| entry.buffer == buffer)
        .filter_map(move |entry| Some((entry.anchor, anchors?.pos(entry.anchor)?)))
}

fn editing(ed: &Editor, view: ViewId) -> bool {
    ed.views
        .get(view)
        .is_some_and(|v| matches!(v.role, ViewRole::Window | ViewRole::Popup { .. }))
}

fn anchor_at(ed: &mut Editor, buffer: BufferId, pos: Pos) -> Option<Entry> {
    ed.flush(buffer);
    let anchor = ed
        .buffers
        .get_mut(buffer)?
        .derived()
        .anchors
        .create(pos, Gravity::Left);
    Some(Entry {
        buffer,
        anchor,
        lookup: None,
        recorded: None,
    })
}

fn point(ed: &mut Editor, view: ViewId) -> Place {
    let buffer = super::flushed_buffer_of(ed, view).ok()?;
    Some((buffer, ed.views[view].sels.primary().head))
}

fn here(ed: &mut Editor, view: ViewId) -> Option<Entry> {
    let (buffer, head) = point(ed, view)?;
    let recorded = recorded_head(ed, buffer, view);
    Some(Entry {
        recorded,
        ..anchor_at(ed, buffer, head)?
    })
}

fn recorded_head(ed: &Editor, buffer: BufferId, view: ViewId) -> Option<Pos> {
    let saved = crate::session::restore::pending_position(ed, buffer, view)?;
    saved.selections.first().map(|(head, _)| *head)
}

fn position(ed: &mut Editor, entry: Entry) -> Option<Pos> {
    ed.flush(entry.buffer);
    ed.buffers.get(entry.buffer)?.anchors().pos(entry.anchor)
}

fn place(ed: &mut Editor, entry: Entry) -> Option<Pos> {
    let pos = position(ed, entry)?;
    Some(entry.recorded.unwrap_or(pos))
}

fn release(ed: &mut Editor, entry: Entry) {
    ed.flush(entry.buffer);
    if let Some(b) = ed.buffers.get_mut(entry.buffer) {
        b.derived().anchors.release(entry.anchor);
    }
}

fn release_all(ed: &mut Editor, entries: impl IntoIterator<Item = Entry>) {
    for entry in entries {
        release(ed, entry);
    }
}

fn release_history(ed: &mut Editor, history: History) {
    release_all(ed, history.back.into_iter().chain(history.forward));
}

fn same(ed: &mut Editor, a: Entry, b: Entry) -> bool {
    a.buffer == b.buffer && place(ed, a).is_some_and(|p| place(ed, b) == Some(p))
}

fn limit(ed: &Editor) -> usize {
    let length = crate::option::opt(ed, HISTORY_LENGTH, BufferId::default(), ViewId::default());
    usize::try_from(length).unwrap_or(0)
}

/// Merge equal places without losing a lookup. A new lookup supplies the return window.
fn push(ed: &mut Editor, list: &mut VecDeque<Entry>, entry: Entry, limit: usize) {
    if let Some(newest) = list.front_mut()
        && same(ed, *newest, entry)
    {
        let dropped = if entry.lookup.is_some() {
            std::mem::replace(newest, entry)
        } else {
            entry
        };
        release(ed, dropped);
    } else {
        list.push_front(entry);
    }
    trim(ed, list, limit);
}

fn apply_limit(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, crate::command::CmdError> {
    let ed = cx.editor();
    let limit = args
        .first()
        .and_then(Value::as_int)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_else(|| limit(ed));
    if let Some(mut table) = ed.ext.remove::<JumpHistories>() {
        for history in table.histories.values_mut() {
            trim(ed, &mut history.back, limit);
            trim(ed, &mut history.forward, limit);
        }
        ed.ext.insert(table);
    }
    Ok(Value::Nil)
}

fn trim(ed: &mut Editor, list: &mut VecDeque<Entry>, limit: usize) {
    while list.len() > limit {
        if let Some(gone) = list.pop_back() {
            release(ed, gone);
        }
    }
}

fn take(ed: &mut Editor, view: ViewId) -> History {
    table_mut(ed).histories.remove(&view).unwrap_or_default()
}

fn put(ed: &mut Editor, view: ViewId, history: History) {
    if ed.views.contains_key(view) {
        table_mut(ed).histories.insert(view, history);
    } else {
        release_history(ed, history);
    }
}

/// Compare with the anchor, since an edit before point can shift both positions.
fn moved(ed: &mut Editor, dest: ViewId, origin: Entry) -> bool {
    let (Some((buffer, head)), Some(at)) = (point(ed, dest), position(ed, origin)) else {
        return false;
    };
    buffer != origin.buffer || origin.lookup.is_some_and(|view| view != dest) || head != at
}

fn commit(ed: &mut Editor, frame: FrameId, origin: Entry) {
    let dest = ops::selected(ed, frame);
    commit_to(ed, dest, origin);
}

fn commit_to(ed: &mut Editor, dest: Option<ViewId>, origin: Entry) {
    if let Some(dest) = dest
        && editing(ed, dest)
        && moved(ed, dest, origin)
    {
        record(ed, dest, origin);
    } else {
        release(ed, origin);
    }
}

impl Open {
    fn observe(&mut self, ed: &mut Editor) {
        let selected = ops::selected(ed, self.frame);
        if selected != self.selected {
            self.selected = selected;
            if let Some(view) = selected {
                self.view = view;
            }
        } else if self.resumed.is_some() && self.resumed == point(ed, self.view) {
            return;
        }
        self.moved = moved(ed, self.view, self.origin);
    }
}

fn update_open(ed: &mut Editor, id: InvocationId, update: impl FnOnce(&mut Open, &mut Editor)) {
    let (id, _) = launch::observed(ed, id, 0);
    let Some((i, mut open)) =
        table(ed).and_then(|t| t.open.iter().copied().enumerate().find(|(_, o)| o.inv == id))
    else {
        return;
    };
    update(&mut open, ed);
    table_mut(ed).open[i] = open;
}

/// Remember moves made before the command starts waiting for its next poll.
pub(crate) fn suspended(ed: &mut Editor, id: InvocationId) {
    update_open(ed, id, Open::observe);
}

/// Ignore changes made by input outside the command's own prompts.
pub(crate) fn resumed(ed: &mut Editor, id: InvocationId) {
    update_open(ed, id, |open, ed| {
        open.selected = ops::selected(ed, open.frame);
        open.resumed = point(ed, open.view);
    });
}

/// Keep the enclosing navigation's anchor until the destination is ready for input.
pub fn defer(cx: &mut Cx<'_>, gate: InvocationId) {
    if let Some(inv) = cx.core().invocation() {
        update_open(cx.editor(), inv.id, |open, _| open.deferred = Some(gate));
    }
}

/// Finish before replaying queued keys. A cancelled read has no destination.
pub fn finish_deferred(ed: &mut Editor, gate: InvocationId, dest: Option<ViewId>) {
    let Some(table) = ed.ext.get_mut::<JumpHistories>() else {
        return;
    };
    if let Some(origin) = table.deferred.remove(&gate) {
        commit_to(ed, dest, origin);
    } else if let Some(i) = table.open.iter().position(|o| o.deferred == Some(gate)) {
        // A wrapper is still running. Its own result decides whether to record the move.
        let mut open = table.open[i];
        open.deferred = None;
        if dest.is_some() {
            open.observe(ed);
        }
        table_mut(ed).open[i] = open;
    }
}

/// A command's first push shares its lifetime with automatic navigation. Outside
/// a command there is no completion callback, so save the focused point immediately.
pub fn push_here(cx: &mut Cx<'_>) -> Result<(), JumpError> {
    if let Some(mut inv) = cx.core().invocation() {
        let depth = dispatch::depth_of(cx, inv.id);
        let (id, depth) = launch::observed(cx.editor(), inv.id, depth);
        inv.id = id;
        return start_navigation(cx, &inv, depth, None);
    }
    let ed = cx.editor();
    let view = ed
        .focused_frame()
        .and_then(|f| ed.focused_view(f))
        .ok_or(JumpError::NoWindow)?;
    let entry = here(ed, view).ok_or(JumpError::NoWindow)?;
    record(ed, view, entry);
    Ok(())
}

fn record(ed: &mut Editor, dest: ViewId, entry: Entry) {
    let limit = limit(ed);
    let mut history = take(ed, dest);
    release_all(ed, history.forward.drain(..));
    push(ed, &mut history.back, entry, limit);
    put(ed, dest, history);
}

/// A lookup whose results can be visited before the last source line arrives.
/// The list's window owns the anchor until the user chooses a result.
#[derive(Clone, Copy, Debug)]
pub struct LookupList {
    view: ViewId,
    entry: Entry,
}

impl LookupList {
    /// End the lookup when the list appears. The command can finish in a different window.
    pub fn shown(ed: &mut Editor, inv: &Invocation, view: ViewId) -> Option<Self> {
        let open = &mut ed.ext.get_mut::<JumpHistories>()?.open;
        let i = open
            .iter()
            .position(|o| o.inv == inv.id && o.origin.lookup.is_some())?;
        let entry = open.swap_remove(i).origin;
        record(ed, view, entry);
        Some(Self { view, entry })
    }

    /// Transfer the entry only if the user hasn't already followed or cleared it.
    pub fn visited(self, ed: &mut Editor, dest: ViewId) {
        if dest == self.view {
            return;
        }
        let Some(history) = table_mut(ed).histories.get_mut(&self.view) else {
            return;
        };
        if let Some(i) = history.back.iter().position(|e| *e == self.entry)
            && let Some(entry) = history.back.remove(i)
        {
            record(ed, dest, entry);
        }
    }
}

fn go(ed: &mut Editor, view: ViewId, pos: Pos) {
    if let Some(v) = ed.views.get_mut(view) {
        let i = v.sels.primary_index();
        let primary = *v.sels.primary();
        v.sels.set(
            i,
            Selection {
                head: pos,
                goal: None,
                ..primary
            },
        );
    }
}

/// Both endpoints count as inside. Let buffer switches handle narrowing because anchor IDs
/// are local to each buffer.
fn widen_for(ed: &mut Editor, view: ViewId, pos: Pos) {
    let Some((buffer, (start, end))) = ed.views.get(view).and_then(|v| Some((v.buffer, v.clip?))) else {
        return;
    };
    ed.flush(buffer);
    let inside = ed.buffers.get(buffer).is_some_and(|b| {
        let anchors = b.anchors();
        anchors
            .pos(start)
            .zip(anchors.pos(end))
            .is_some_and(|(start, end)| (start..=end).contains(&pos))
    });
    if !inside {
        ops::widen(ed, view);
    }
}

/// Even a failed step discards dead entries and entries at point. Strong dedication
/// leaves a refused target first in the list.
pub fn step(ed: &mut Editor, view: ViewId, forward: bool) -> Result<(), JumpError> {
    step_matching(ed, view, forward, false).map(drop)
}

/// Step through lookups only. Return the window to continue from for a count.
pub fn step_lookup(ed: &mut Editor, view: ViewId, forward: bool) -> Result<ViewId, JumpError> {
    step_matching(ed, view, forward, true)
}

fn step_matching(
    ed: &mut Editor,
    view: ViewId,
    forward: bool,
    lookup_only: bool,
) -> Result<ViewId, JumpError> {
    let mut history = take(ed, view);
    let stepped = step_in(ed, view, &mut history, forward, lookup_only);
    put(ed, view, history);
    stepped
}

/// A closed window leaves its place reachable in the window holding the history.
fn return_window(ed: &Editor, from: ViewId, origin: ViewId) -> ViewId {
    if from != origin
        && let Some(loc) = ops::locate(ed, origin)
        && ops::locate(ed, from).is_some_and(|here| here.frame == loc.frame)
    {
        return origin;
    }
    from
}

/// Show the target before consuming its entry. A dedicated window may refuse it.
fn visit(ed: &mut Editor, from: ViewId, target: ViewId, entry: Entry, pos: Pos) -> Result<ViewId, JumpError> {
    let window = ed.views.get(target).ok_or(JumpError::NoWindow)?;
    let view = if window.buffer == entry.buffer {
        widen_for(ed, target, pos);
        target
    } else {
        if window.dedicated == Dedication::Strong {
            return Err(JumpError::Dedicated);
        }
        ops::show(ed, target, entry.buffer).map_err(|_| JumpError::NoWindow)?
    };
    // When a side window redirected the visit, show already selected the main window.
    if target != from && view == target {
        ops::select(ed, view).map_err(|_| JumpError::NoWindow)?;
    }
    go(ed, view, pos);
    if let Some(recorded) = entry.recorded {
        crate::session::restore::expect_head(ed, entry.buffer, view, recorded);
    }
    Ok(view)
}

fn step_in(
    ed: &mut Editor,
    from_view: ViewId,
    history: &mut History,
    forward: bool,
    lookup_only: bool,
) -> Result<ViewId, JumpError> {
    let current = super::flushed_buffer_of(ed, from_view).map_err(|_| JumpError::NoWindow)?;
    let head = ed.views[from_view].sels.primary().head;
    let (from, to) = if forward {
        (&mut history.forward, &mut history.back)
    } else {
        (&mut history.back, &mut history.forward)
    };
    let recorded = recorded_head(ed, current, from_view);
    let here = recorded.unwrap_or(head);
    let mut i = 0;
    let (entry, pos, target) = loop {
        let Some(&first) = from.get(i) else {
            return Err(if forward {
                JumpError::NoLater
            } else {
                JumpError::NoEarlier
            });
        };
        let dest = if lookup_only {
            let Some(origin) = first.lookup else {
                // A plain step can still visit these places, even after a failed lookup step.
                i += 1;
                continue;
            };
            return_window(ed, from_view, origin)
        } else {
            from_view
        };
        if let Some(pos) = position(ed, first)
            && (dest != from_view || first.buffer != current || first.recorded.unwrap_or(pos) != here)
        {
            break (first, pos, dest);
        }
        from.remove(i);
        release(ed, first);
    };
    let view = visit(ed, from_view, target, entry, pos)?;
    from.remove(i);
    release(ed, entry);
    let Some(left) = anchor_at(ed, current, head) else {
        return Ok(view);
    };
    let left = Entry {
        recorded,
        lookup: entry.lookup.map(|_| from_view),
        ..left
    };
    let limit = limit(ed);
    if view == from_view {
        push(ed, to, left, limit);
    } else {
        // A redirected step's way back belongs to the window that took the place.
        let mut dest = take(ed, view);
        let list = if forward {
            &mut dest.back
        } else {
            &mut dest.forward
        };
        push(ed, list, left, limit);
        put(ed, view, dest);
    }
    Ok(view)
}

pub fn clear(ed: &mut Editor, view: Option<ViewId>) {
    let Some(table) = ed.ext.get_mut::<JumpHistories>() else {
        return;
    };
    let gone: Vec<History> = match view {
        Some(view) => table.histories.remove(&view).into_iter().collect(),
        None => table.histories.drain().map(|(_, h)| h).collect(),
    };
    for history in gone {
        release_history(ed, history);
    }
}

/// Keeps jump histories with their window positions when two views trade places ([`ops::swap`]).
pub(crate) fn swapped(ed: &mut Editor, a: ViewId, b: ViewId) {
    let Some(table) = ed.ext.get_mut::<JumpHistories>() else {
        return;
    };
    let of_a = table.histories.remove(&a);
    let of_b = table.histories.remove(&b);
    if let Some(history) = of_a {
        table.histories.insert(b, history);
    }
    if let Some(history) = of_b {
        table.histories.insert(a, history);
    }
}

/// `None` marks a killed buffer until a step discards its entry.
pub type Place = Option<(BufferId, Pos)>;

/// `view`'s back and forward lists, newest first.
pub fn lists(ed: &mut Editor, view: ViewId) -> (Vec<Place>, Vec<Place>) {
    let (back, forward): (Vec<Entry>, Vec<Entry>) = match table(ed).and_then(|t| t.histories.get(&view)) {
        Some(h) => (
            h.back.iter().copied().collect(),
            h.forward.iter().copied().collect(),
        ),
        None => return (Vec::new(), Vec::new()),
    };
    let mut places = |entries: Vec<Entry>| -> Vec<Place> {
        entries
            .into_iter()
            .map(|e| position(ed, e).map(|p| (e.buffer, p)))
            .collect()
    };
    let back = places(back);
    (back, places(forward))
}

/// A buffer, a byte offset and, for a lookup, the window to return to.
pub type SavedPlace = (BufferId, Pos, Option<ViewId>);

/// Session order is newest first so truncation drops the oldest jumps.
pub type Places = Vec<SavedPlace>;

/// Read without flushing because session recording runs after the batch. Omit dead buffers.
pub fn places(ed: &Editor, view: ViewId) -> (Places, Places) {
    let Some(history) = table(ed).and_then(|t| t.histories.get(&view)) else {
        return (Vec::new(), Vec::new());
    };
    let live = |list: &VecDeque<Entry>| -> Places {
        list.iter()
            .filter_map(|e| {
                let b = ed.buffers.get(e.buffer)?;
                let pos = e.recorded.or_else(|| b.anchors().pos(e.anchor))?;
                Some((e.buffer, pos, e.lookup))
            })
            .collect()
    };
    (live(&history.back), live(&history.forward))
}

/// Keep recorded offsets until the replacement buffer has its text. Preserve navigation
/// since the layout appeared.
pub(crate) fn text_arrived(ed: &mut Editor, from: BufferId, into: BufferId) {
    ed.flush(from);
    ed.flush(into);
    let pending = crate::session::restore::text_pending(ed, into);
    let Some(mut table) = ed.ext.remove::<JumpHistories>() else {
        return;
    };
    for entry in table.entries_mut() {
        if entry.buffer == from
            && (from != into || entry.recorded.is_some())
            && let Some(pos) = place(ed, *entry)
            && let Some(b) = ed.buffers.get(into)
            && let Some(new) = anchor_at(ed, into, crate::view::config::clamp(b.text(), pos))
        {
            release(ed, *entry);
            *entry = Entry {
                recorded: entry.recorded.filter(|_| pending),
                lookup: entry.lookup,
                ..new
            };
        }
    }
    ed.ext.insert(table);
}

pub(crate) fn settle(ed: &mut Editor) {
    let Some(mut table) = ed.ext.remove::<JumpHistories>() else {
        return;
    };
    for entry in table.entries_mut() {
        entry.recorded = entry
            .recorded
            .filter(|_| crate::session::restore::text_pending(ed, entry.buffer));
    }
    ed.ext.insert(table);
}

pub fn set_places(ed: &mut Editor, view: ViewId, back: &[SavedPlace], forward: &[SavedPlace]) {
    if !ed.views.contains_key(view) {
        return;
    }
    let limit = limit(ed);
    let mut anchored = |places: &[SavedPlace]| -> VecDeque<Entry> {
        places
            .iter()
            .take(limit)
            .filter_map(|&(buffer, pos, lookup)| {
                // A recorded place in a file changed since may fall inside a character or past the end.
                ed.flush(buffer);
                let b = ed.buffers.get(buffer)?;
                let entry = anchor_at(ed, buffer, crate::view::config::clamp(b.text(), pos))?;
                let recorded = crate::session::restore::text_pending(ed, buffer).then_some(pos);
                Some(Entry {
                    recorded,
                    lookup,
                    ..entry
                })
            })
            .collect()
    };
    let history = History {
        back: anchored(back),
        forward: anchored(forward),
    };
    let old = take(ed, view);
    release_history(ed, old);
    put(ed, view, history);
}

/// API clients must leave the user's history and pending search untouched.
pub fn records_navigation(inv: &Invocation) -> bool {
    !matches!(inv.origin, InvokeOrigin::Api(_))
}

/// A restarted search or one resumed after `isearch.edit` keeps its first origin.
pub fn search_started(ed: &mut Editor, inv: &Invocation) {
    if !records_navigation(inv) || !editing(ed, inv.view) {
        return;
    }
    // The starter returns before the user accepts or cancels the search.
    let (id, _) = launch::observed(ed, inv.id, 0);
    let listed = ed.ext.get_mut::<JumpHistories>().and_then(|t| {
        let i = t.open.iter().position(|o| o.inv == id)?;
        Some(t.open.swap_remove(i).origin)
    });
    let pending = table(ed).and_then(|t| t.search);
    if let Some(pending) = pending
        && ed.buffers.get(pending.buffer).is_some()
    {
        if let Some(origin) = listed {
            release(ed, origin);
        }
        return;
    }
    if let Some(origin) = listed.or_else(|| here(ed, inv.view)) {
        table_mut(ed).search = Some(origin);
    }
}

/// A handoff to query replacement, export or jump labels counts as finishing the search.
pub fn search_ended(ed: &mut Editor, frame: FrameId, done: bool) {
    let Some(origin) = ed.ext.get_mut::<JumpHistories>().and_then(|t| t.search.take()) else {
        return;
    };
    if done {
        commit(ed, frame, origin);
    } else {
        release(ed, origin);
    }
}

/// A manual push supplies its own origin. An enclosing navigation always wins.
fn start_navigation(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    depth: usize,
    command: Option<&str>,
) -> Result<(), JumpError> {
    if !records_navigation(inv) {
        return Ok(());
    }
    let ed = cx.editor();
    if !editing(ed, inv.view) || table(ed).is_some_and(|t| t.open.iter().any(|o| o.inv == inv.id)) {
        return Ok(());
    }
    if let Some(name) = command {
        let names = crate::option::opt(ed, COMMANDS, inv.buffer, inv.view);
        if !table_mut(ed).listed.contains(names, name) {
            return Ok(());
        }
    }
    // A command run by an API client can call another command from Lua.
    if depth > 1
        && cx
            .runtime()
            .running
            .borrow()
            .get(inv.id)
            .is_some_and(|r| !r.stack().all(records_navigation))
    {
        return Ok(());
    }
    drop_finished(cx);
    let ed = cx.editor();
    let mut origin = here(ed, inv.view).ok_or(JumpError::NoWindow)?;
    origin.lookup = command.is_some_and(is_lookup).then_some(inv.view);
    let selected = ops::selected(ed, inv.frame);
    table_mut(ed).open.push(Open {
        inv: inv.id,
        depth,
        deferred: None,
        origin,
        frame: inv.frame,
        view: inv.view,
        selected,
        resumed: None,
        moved: false,
    });
    Ok(())
}

struct Navigations;

impl InvocationObserver for Navigations {
    fn begin(&self, cx: &mut Cx<'_>, inv: &Invocation, def: &CommandDef, depth: usize) {
        let _ = start_navigation(cx, inv, depth, Some(&def.name));
    }

    fn end(&self, cx: &mut Cx<'_>, inv: &Invocation, _def: &CommandDef, depth: usize, result: &CmdResult) {
        let ed = cx.editor();
        let Some(table) = ed.ext.get_mut::<JumpHistories>() else {
            return;
        };
        let Some(i) = table
            .open
            .iter()
            .position(|o| o.inv == inv.id && o.depth == depth)
        else {
            return;
        };
        let mut open = table.open.swap_remove(i);
        if result.is_ok() {
            if let Some(gate) = open.deferred {
                table.deferred.insert(gate, open.origin);
                return;
            }
            open.observe(ed);
            if open.moved && editing(ed, open.view) {
                return record(ed, open.view, open.origin);
            }
        }
        release(ed, open.origin);
    }
}

/// A panic or dropped task can skip [`InvocationObserver::end`].
fn drop_finished(cx: &mut Cx<'_>) {
    let Some(open) = table(cx.editor())
        .filter(|t| !t.open.is_empty())
        .map(|t| t.open.iter().map(|o| o.inv).collect::<Vec<_>>())
    else {
        return;
    };
    let stale: Vec<InvocationId> = {
        let running = cx.runtime().running.borrow();
        open.into_iter().filter(|id| running.get(*id).is_none()).collect()
    };
    let ed = cx.editor();
    for id in stale {
        loop {
            let table = table_mut(ed);
            let Some(i) = table.open.iter().position(|o| o.inv == id) else {
                break;
            };
            let open = table.open.swap_remove(i);
            release(ed, open.origin);
        }
    }
}

fn sweep(cx: &mut Cx<'_>) {
    forget_closed(cx.editor());
    drop_finished(cx);
}

fn forget_closed(ed: &mut Editor) {
    let Some(table) = table(ed) else {
        return;
    };
    let views = &ed.views;
    if table.histories.keys().all(|view| views.contains_key(*view)) {
        return;
    }
    let gone: Vec<ViewId> = table
        .histories
        .keys()
        .copied()
        .filter(|view| !views.contains_key(*view))
        .collect();
    for view in gone {
        let history = take(ed, view);
        release_history(ed, history);
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.invocation_observer(Rc::new(Navigations));
    reg.background("jump.sweep", sweep);
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_display::RouteEpoch;
    use ned_text::Text;

    use super::*;
    use crate::buffer::BufferSpec;

    fn editor() -> (Editor, FrameId, ViewId, BufferId) {
        let mut ed = Editor::new(RouteEpoch::new());
        let a =
            ed.create_buffer(BufferSpec::scratch("a").with_text(Text::from("0123456789".repeat(4).as_str())));
        let frame = ed.create_frame(a, (640, 480), 1.0);
        let view = ed.focused_view(frame).expect("the frame's window");
        (ed, frame, view, a)
    }

    fn head(ed: &Editor, view: ViewId) -> (BufferId, Pos) {
        let v = &ed.views[view];
        (v.buffer, v.sels.primary().head)
    }

    fn navigate(ed: &mut Editor, frame: FrameId, view: ViewId, pos: Pos) {
        let origin = here(ed, view).expect("an origin");
        go(ed, view, pos);
        commit(ed, frame, origin);
    }

    fn positions(places: &[Place]) -> Vec<Option<Pos>> {
        places.iter().map(|p| p.map(|(_, pos)| pos)).collect()
    }

    fn back_forward(ed: &mut Editor, view: ViewId) -> (Vec<Option<Pos>>, Vec<Option<Pos>>) {
        let (back, forward) = lists(ed, view);
        (positions(&back), positions(&forward))
    }

    #[test]
    fn a_search_begun_before_the_text_is_there_goes_back_to_the_recorded_place() {
        let (mut ed, frame, view, loading) = editor();
        let b = ed.buffers.get_mut(loading).expect("the buffer");
        b.flags.insert(crate::buffer::BufferFlags::LOADING);
        b.file = Some(crate::files::FileBinding::default());
        crate::session::restore::expect_head(&mut ed, loading, view, 45);
        let origin = here(&mut ed, view);
        table_mut(&mut ed).search = origin;
        let text = Text::from("x".repeat(60).as_str());
        let file = ed.create_buffer(BufferSpec::scratch("file").with_text(text));
        ops::show(&mut ed, view, file).expect("shown");
        text_arrived(&mut ed, loading, file);
        ed.kill_buffer(loading);
        go(&mut ed, view, 5);
        search_ended(&mut ed, frame, true);
        assert_eq!(back_forward(&mut ed, view), (vec![Some(45)], vec![]));
    }

    #[test]
    fn a_push_merges_with_an_equal_newest_place_and_keeps_the_limit() {
        let (mut ed, _, _, a) = editor();
        let mut list = VecDeque::new();
        let at = |ed: &mut Editor, pos| anchor_at(ed, a, pos).expect("an anchor");
        for pos in [1, 2, 3] {
            let entry = at(&mut ed, pos);
            push(&mut ed, &mut list, entry, 2);
        }
        let positions: Vec<_> = list.iter().map(|e| position(&mut ed, *e)).collect();
        assert_eq!(positions, [Some(3), Some(2)], "the oldest place fell off");
        let merged = at(&mut ed, 3);
        push(&mut ed, &mut list, merged, 2);
        assert_eq!(list.len(), 2, "an equal newest place is merged");
        assert_eq!(position(&mut ed, merged), None, "its anchor is released");
        let duplicate = at(&mut ed, 3);
        push(&mut ed, &mut list, duplicate, 1);
        assert_eq!(list.len(), 1);
        let entry = at(&mut ed, 9);
        let kept: Vec<Entry> = list.iter().copied().collect();
        push(&mut ed, &mut list, entry, 0);
        assert!(list.is_empty(), "0 keeps nothing");
        assert!(
            kept.into_iter().all(|e| position(&mut ed, e).is_none()),
            "every anchor is released"
        );
    }

    #[test]
    fn a_step_drops_the_dead_places_and_the_one_at_point() {
        let (mut ed, frame, view, a) = editor();
        let b = ed.create_buffer(BufferSpec::scratch("b").with_text(Text::from("bbbb")));
        navigate(&mut ed, frame, view, 7);
        ops::show(&mut ed, view, b).expect("b is shown");
        let origin = here(&mut ed, view).expect("an origin");
        ops::show(&mut ed, view, a).expect("a again");
        go(&mut ed, view, 7);
        commit(&mut ed, frame, origin);
        navigate(&mut ed, frame, view, 3);
        ed.kill_buffer(b);
        go(&mut ed, view, 3);
        let (back, _) = lists(&mut ed, view);
        assert_eq!(
            back,
            [Some((a, 7)), None, Some((a, 0))],
            "a killed buffer's place stays"
        );
        go(&mut ed, view, 7);
        step(&mut ed, view, false).expect("the place before the dead one");
        assert_eq!(
            head(&ed, view),
            (a, 0),
            "the place at point and the dead one were dropped (J17.2)"
        );
        assert_eq!(back_forward(&mut ed, view), (vec![], vec![Some(7)]));
    }

    #[test]
    fn a_step_into_another_buffer_leaves_the_narrowing_and_that_buffers_anchors_alone() {
        let (mut ed, frame, view, a) = editor();
        let b = ed.create_buffer(BufferSpec::scratch("b").with_text(Text::from("bbbb")));
        // Anchor IDs are local to each buffer. Reuse the narrowing's IDs in `b` at unrelated positions.
        let bystanders: Vec<Entry> = (0..16)
            .map(|_| anchor_at(&mut ed, b, 3).expect("an anchor of b"))
            .collect();
        ops::show(&mut ed, view, b).expect("b is shown");
        go(&mut ed, view, 1);
        let origin = here(&mut ed, view).expect("an origin in b");
        ops::show(&mut ed, view, a).expect("a again");
        commit(&mut ed, frame, origin);
        let start = anchor_at(&mut ed, a, 10).expect("an anchor").anchor;
        let end = anchor_at(&mut ed, a, 30).expect("an anchor").anchor;
        ed.views[view].clip = Some((start, end));
        go(&mut ed, view, 20);
        step(&mut ed, view, false).expect("back into b");
        assert_eq!(head(&ed, view), (b, 1));
        assert!(
            bystanders.into_iter().all(|e| position(&mut ed, e) == Some(3)),
            "no anchor of b was released"
        );
        assert_eq!(
            ed.views[view].clip,
            Some((start, end)),
            "the narrowing is the buffer switch's business"
        );
        let ends = [start, end].map(|anchor| Entry {
            buffer: a,
            anchor,
            lookup: None,
            recorded: None,
        });
        assert_eq!(ends.map(|e| position(&mut ed, e)), [Some(10), Some(30)]);
    }

    #[test]
    fn a_restored_place_inside_a_character_or_past_the_end_is_clamped() {
        let mut ed = Editor::new(RouteEpoch::new());
        let b = ed.create_buffer(BufferSpec::scratch("b").with_text(Text::from("aé b")));
        let frame = ed.create_frame(b, (640, 480), 1.0);
        let view = ed.focused_view(frame).expect("the frame's window");
        // Byte 2 lies inside `é` (bytes 1..3); 99 is past the text's end.
        set_places(&mut ed, view, &[(b, 2, None), (b, 99, None)], &[]);
        let (back, _) = places(&ed, view);
        assert_eq!(back, [(b, 1, None), (b, 5, None)]);
    }
}
