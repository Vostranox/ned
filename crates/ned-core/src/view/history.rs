// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Window buffer history tracks point with an anchor and the first line by number.
//! Back and forward bypass `record` so they preserve the return path. When history runs
//! out, cycling continues through the buffer list.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{AnchorId, BufferId, ErrorKind, Kinded, Pos, ViewId};
use ned_layout::Top;
use ned_text::{Anchor, Gravity, SelSnapshot, Selection};

use super::config::clamp;
use super::view::View;
use crate::buffer::kind::Defaults;
use crate::buffer::{Buffer, Visibility};
use crate::editor::Editor;
use crate::option::OptType;
use crate::registry::{RegisterError, Registrar};

crate::declare_options! {
    /// Choose when buffer cycling skips hidden buffers. The default `bury_or_kill` skips them when a
    /// window gives up its buffer. `always` also skips them for `\[buffer.previous]` and `\[buffer.next]`.
    /// `never` includes them in every case.
    pub CYCLE_SKIP: Arc<str> = "buffers.cycle_skip", default Arc::from("bury_or_kill"), scopes GLOBAL,
        type skip_values();
}

fn skip_values() -> OptType {
    OptType::Enum(Arc::from([
        Arc::from("bury_or_kill"),
        Arc::from("always"),
        Arc::from("never"),
    ]))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Leaving {
    Cycle,
    GiveUp,
    /// A buffer moved to another frame. The walk includes hidden buffers even with `buffers.cycle_skip`
    /// set to `always`.
    PopOut,
}

pub fn skips_hidden(ed: &Editor, why: Leaving, buffer: BufferId, view: ViewId) -> bool {
    match &*crate::option::opt(ed, CYCLE_SKIP, buffer, view) {
        "always" => true,
        "never" => false,
        _ => why == Leaving::GiveUp,
    }
}

#[derive(Default)]
struct Visits {
    last: Option<BufferId>,
    tick: u64,
    directories: VecDeque<PathBuf>,
}

/// Let `note_visit` record the new path when the renamed buffer has focus.
pub(crate) fn file_renamed(ed: &mut Editor, buffer: BufferId) {
    if let Some(visits) = ed.ext.get_mut::<Visits>()
        && visits.last == Some(buffer)
    {
        visits.last = None;
    }
}

/// Record actual focus, including a visit to a buffer already shown in another window.
/// A prompt and its previews never become visits.
pub(super) fn note_visit(cx: &mut crate::Cx<'_>) {
    let ed = cx.editor();
    let Some(view) = ed
        .focused_frame()
        .and_then(|frame| ed.focused_view(frame))
        .and_then(|id| ed.views.get(id))
    else {
        return;
    };
    if !matches!(view.role, super::ViewRole::Window | super::ViewRole::Popup { .. }) {
        return;
    }
    let buffer = view.buffer;
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let visits = ed.ext.get_or_default::<Visits>();
    let dir = view.directory(b);
    if !b.props.is_internal() && visits.directories.front().map(|d| d.as_path()) != Some(dir) {
        visits.directories.retain(|other| other != dir);
        visits.directories.push_front(dir.to_owned());
        visits.directories.truncate(HISTORY_LIMIT);
    }
    if visits.last == Some(buffer) {
        return;
    }
    visits.last = Some(buffer);
    visits.tick += 1;
    b.last_visited = visits.tick;
    if !b.flags.contains(crate::buffer::BufferFlags::LOADING)
        && let Some(path) = b.file.as_ref().map(|f| f.path.clone())
    {
        crate::files::visit::revisited(cx, buffer, &path);
    }
}

/// Directories of recently focused buffers, newest first, including buffers since closed.
pub fn visited_directories(ed: &Editor) -> impl Iterator<Item = &Path> {
    ed.ext
        .get::<Visits>()
        .into_iter()
        .flat_map(|visits| visits.directories.iter().map(PathBuf::as_path))
}

/// Origin first, then buffers by last visit. Window history also orders buffers restored
/// from a session, before they have a visit in this process.
pub fn by_recency(ed: &Editor, origin: ViewId) -> Vec<BufferId> {
    visit_order(
        ed,
        origin,
        ed.views.get(origin).map(|v| v.buffer).unwrap_or_default(),
    )
}

fn visit_order(ed: &Editor, origin: ViewId, current: BufferId) -> Vec<BufferId> {
    let mut seen = HashSet::new();
    let mut order = Vec::new();
    let mut add = |b: BufferId| {
        if seen.insert(b) {
            order.push(b);
        }
    };
    let mut windows: Vec<_> = ed
        .views
        .iter()
        .filter(|(id, v)| *id != origin && v.role == super::ViewRole::Window)
        .map(|(id, v)| (id, v.used))
        .collect();
    windows.sort_by_key(|(_, used)| std::cmp::Reverse(*used));
    for view in std::iter::once(origin).chain(windows.into_iter().map(|(id, _)| id)) {
        if let Some(v) = ed.views.get(view) {
            add(if view == origin { current } else { v.buffer });
            v.history.previous.iter().rev().for_each(|e| add(e.buffer));
        }
    }
    ed.buffers.iter().for_each(|(id, _)| add(id));
    order.sort_by_key(|&id| {
        (
            id != current,
            std::cmp::Reverse(ed.buffers.get(id).map_or(0, |b| b.last_visited)),
        )
    });
    order
}

/// List buffers shown in no other window first, then visible buffers, then the origin buffer.
/// The origin window may temporarily show a preview.
pub fn by_visibility(ed: &Editor, origin: ViewId, current: BufferId) -> Vec<BufferId> {
    let shown: HashSet<BufferId> = ed
        .frames
        .iter()
        .filter_map(|(_, frame)| frame.tab())
        .flat_map(super::Tab::windows)
        .filter(|&id| id != origin)
        .filter_map(|id| ed.views.get(id).map(|v| v.buffer))
        .collect();
    let (visible, rest): (Vec<BufferId>, Vec<BufferId>) = visit_order(ed, origin, current)
        .into_iter()
        .filter(|&b| b != current)
        .partition(|b| shown.contains(b));
    rest.into_iter().chain(visible).chain([current]).collect()
}

pub const HISTORY_LIMIT: usize = 100;

/// Preview copies share the original point anchor.
#[derive(Clone, Debug)]
pub struct HistoryEntry {
    pub buffer: BufferId,
    point: Rc<Anchor>,
    pub top_line: u32,
}

impl HistoryEntry {
    pub fn new(buffer: &mut Buffer, head: Pos, top_line: u32) -> Self {
        Self {
            buffer: buffer.id,
            point: Rc::new(buffer.anchors_mut().hold(head, Gravity::Left)),
            top_line,
        }
    }

    /// Where its point is now (after `Editor::flush`); `None` once the buffer is gone.
    pub fn head(&self, ed: &Editor) -> Option<Pos> {
        ed.buffers.get(self.buffer)?.anchors().pos(self.point.id())
    }

    pub(crate) fn set_head(&self, buffer: &mut Buffer, head: Pos) {
        if buffer.anchors().pos(self.point.id()) != Some(head) {
            buffer.anchors_mut().set(self.point.id(), head);
        }
    }
}

/// Restore window history, live windows and jump history by row identity on refresh.
pub fn points(ed: &Editor, buffer: BufferId) -> impl Iterator<Item = (AnchorId, Pos)> {
    ed.views
        .iter()
        .flat_map(|(_, v)| v.history.previous.iter().chain(&v.history.next).chain(&v.seen))
        .filter(move |entry| entry.buffer == buffer)
        .filter_map(|entry| Some((entry.point.id(), entry.head(ed)?)))
        .chain(super::jumps::points(ed, buffer))
}

pub(crate) fn followed(ed: &Editor, buffer: BufferId, point: AnchorId) -> Option<ViewId> {
    let of = |v: &View| v.seen.as_ref().is_some_and(|seen| seen.point.id() == point);
    let mut views = ed.views.iter().filter(|(_, v)| v.buffer == buffer);
    views.find(|(_, v)| of(v)).map(|(id, _)| id)
}

/// A temporary visit's return position. Its anchors track edits while another window or buffer
/// is selected and are released when the visit ends or is abandoned.
#[derive(Debug)]
pub struct SavedPlace {
    pub buffer: BufferId,
    selections: SelSnapshot,
    ends: Vec<(Anchor, Option<Anchor>)>,
    first: Anchor,
    top: Top,
    hscroll: u32,
}

impl SavedPlace {
    pub fn capture(ed: &mut Editor, view: ViewId) -> Option<Self> {
        let buffer = super::flushed_buffer_of(ed, view).ok()?;
        let v = ed.views.get(view)?;
        let selections = v.sels.snapshot();
        let top = v.layout.top();
        let hscroll = v.layout.hscroll();
        let b = ed.buffers.get_mut(buffer)?;
        let first = b.text().line_range(top.block).start;
        let anchors = b.derived().anchors;
        let mut hold = |pos| anchors.hold(pos, Gravity::Left);
        Some(Self {
            buffer,
            first: hold(first),
            ends: selections
                .sels
                .iter()
                .map(|s| (hold(s.head), s.mark.map(&mut hold)))
                .collect(),
            selections,
            top,
            hscroll,
        })
    }

    /// Read the selections behind a preview without leaving it. Flush the saved buffer first.
    pub fn selections(&self, ed: &Editor) -> Option<SelSnapshot> {
        let anchors = ed.buffers.get(self.buffer)?.anchors();
        let mut selections = self.selections.clone();
        for (s, (head, mark)) in Arc::make_mut(&mut selections.sels).iter_mut().zip(&self.ends) {
            s.head = anchors.pos(head.id()).unwrap_or(s.head);
            s.mark = mark.as_ref().and_then(|a| anchors.pos(a.id()));
        }
        Some(selections)
    }

    /// Strong dedication can prevent restoring the saved buffer.
    pub fn restore(&self, ed: &mut Editor, view: ViewId) -> Result<(), super::ops::WindowError> {
        let view = super::ops::show(ed, view, self.buffer)?;
        ed.flush(self.buffer);
        let b = ed
            .buffers
            .get(self.buffer)
            .ok_or(super::ops::WindowError::NoWindow)?;
        let selections = self.selections(ed).ok_or(super::ops::WindowError::NoWindow)?;
        let mut top = self.top;
        if let Some(first) = b.anchors().pos(self.first.id()) {
            top.block = b.text().line_of(first);
        }
        let v = ed.views.get_mut(view).ok_or(super::ops::WindowError::NoWindow)?;
        v.sels.restore(&selections);
        v.layout.set_top(top);
        v.layout.set_hscroll(self.hscroll);
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub struct WindowHistory {
    /// Older buffers, newest last.
    pub previous: Vec<HistoryEntry>,
    /// Buffers left by going back, newest last.
    pub next: Vec<HistoryEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum HistoryError {
    #[error("no such window")]
    NoWindow,
    #[error("No previous buffer")]
    NoPrevious,
    #[error("No next buffer")]
    NoNext,
}

impl Kinded for HistoryError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::NotFound
    }
}

/// Call before switching buffers. This ends a walk back.
pub fn record(ed: &mut Editor, view: ViewId) {
    if super::flushed_buffer_of(ed, view).is_ok()
        && let Some(entry) = leave(ed, view)
        && let Some(v) = ed.views.get_mut(view)
    {
        push(&mut v.history, entry);
    }
}

/// Reuse the window's anchor so a render already in progress can restore it.
fn leave(ed: &mut Editor, view: ViewId) -> Option<HistoryEntry> {
    let Editor { views, buffers, .. } = ed;
    let v = views.get_mut(view)?;
    note(v, buffers.get_mut(v.buffer)?);
    v.seen.take()
}

fn note(v: &mut View, b: &mut Buffer) {
    let (head, top_line) = (v.sels.primary().head, v.layout.top().block);
    match &mut v.seen {
        Some(seen) if seen.buffer == v.buffer => {
            seen.set_head(b, head);
            seen.top_line = top_line;
        }
        seen => *seen = Some(HistoryEntry::new(b, head, top_line)),
    }
}

fn push(history: &mut WindowHistory, entry: HistoryEntry) {
    append(&mut history.previous, entry);
    history.next.clear();
}

fn append(list: &mut Vec<HistoryEntry>, entry: HistoryEntry) {
    list.retain(|e| e.buffer != entry.buffer);
    list.push(entry);
    if list.len() > HISTORY_LIMIT {
        list.remove(0);
    }
}

/// Catch switches missed by window operations once per batch. The result also includes
/// new views and switches already recorded.
pub(crate) fn note_switches(ed: &mut Editor) -> Vec<ViewId> {
    let Editor { views, buffers, .. } = ed;
    let mut switched = Vec::new();
    for (id, v) in views.iter_mut() {
        if v.seen.as_ref().is_none_or(|seen| seen.buffer != v.buffer) {
            switched.push(id);
        }
        if let Some(left) = v.seen.take_if(|seen| seen.buffer != v.buffer)
            && buffers.get(left.buffer).is_some()
        {
            push(&mut v.history, left);
        }
        if let Some(b) = buffers.get_mut(v.buffer) {
            note(v, b);
        }
    }
    switched
}

pub fn back(ed: &mut Editor, view: ViewId) -> Result<BufferId, HistoryError> {
    walk(ed, view, true, Leaving::Cycle)
}

pub fn give_up(ed: &mut Editor, view: ViewId) -> Result<BufferId, HistoryError> {
    walk(ed, view, true, Leaving::GiveUp)
}

pub(crate) fn after_pop_out(ed: &mut Editor, view: ViewId) {
    if walk(ed, view, true, Leaving::PopOut).is_err() {
        // The walk exhausted this space. A global fallback could bring a moved buffer back.
        let other = super::ops::empty_replacement(ed, Some(ed.views[view].buffer));
        ed.show_buffer(view, other);
    }
}

pub fn forward(ed: &mut Editor, view: ViewId) -> Result<BufferId, HistoryError> {
    walk(ed, view, false, Leaving::Cycle)
}

fn walk(ed: &mut Editor, view: ViewId, back: bool, why: Leaving) -> Result<BufferId, HistoryError> {
    let current = super::flushed_buffer_of(ed, view).map_err(|_| HistoryError::NoWindow)?;
    let leaving = leave(ed, view).ok_or(HistoryError::NoWindow)?;
    // Restore both lists even if the walk finds no other buffer.
    let mut history = std::mem::take(&mut ed.views[view].history);
    let skip = why != Leaving::PopOut && skips_hidden(ed, why, current, view);
    let defaults = Defaults::of(ed);
    // With `space.buffers = own`, only visit buffers in the frame's space.
    let frame = super::ops::locate(ed, view).map(|at| at.frame);
    let in_space = |ed: &Editor, b: BufferId| {
        frame.is_none_or(|f| crate::space::filter(ed, f).is_none_or(|held| held.contains(&b)))
    };
    let shown = |ed: &Editor, b: BufferId| {
        b != current && ed.buffers.get(b).is_some() && in_space(ed, b) && !(skip && hidden(ed, b, &defaults))
    };
    let (from, to) = if back {
        (&mut history.previous, &mut history.next)
    } else {
        (&mut history.next, &mut history.previous)
    };
    let found = from
        .iter()
        .rposition(|e| shown(ed, e.buffer))
        .map(|i| from.remove(i));
    let target = match &found {
        Some(entry) => Some(entry.buffer),
        None => cycle(ed, current, back, &shown),
    };
    let v = &mut ed.views[view];
    let Some(target) = target else {
        v.history = history;
        v.seen = Some(leaving);
        return Err(if back {
            HistoryError::NoPrevious
        } else {
            HistoryError::NoNext
        });
    };
    append(to, leaving);
    v.history = history;
    match found {
        Some(entry) => {
            show_again(ed, view, &entry);
            // Setting `seen` hides this switch from the batch check, so notify `Messages` here.
            if let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == target) {
                v.seen = Some(entry);
            }
            crate::prompt::messages::opened(ed, &[view]);
        }
        None => {
            ed.show_buffer(view, target);
        }
    }
    Ok(target)
}

fn cycle(
    ed: &Editor,
    current: BufferId,
    back: bool,
    shown: &impl Fn(&Editor, BufferId) -> bool,
) -> Option<BufferId> {
    let listed: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(id, b)| *id == current || !b.props.is_internal())
        .map(|(id, _)| id)
        .collect();
    let at = listed.iter().position(|b| *b == current).unwrap_or(0);
    let n = listed.len();
    (1..n)
        .map(|step| {
            if back {
                (at + n - step) % n
            } else {
                (at + step) % n
            }
        })
        .map(|i| listed[i])
        .find(|b| shown(ed, *b))
}

pub(crate) fn show_again(ed: &mut Editor, view: ViewId, entry: &HistoryEntry) {
    let shown = ed.show_buffer(view, entry.buffer);
    let Some(head) = entry.head(ed) else { return };
    let Some(text) = ed.buffers.get(entry.buffer).map(|b| b.text()) else {
        return;
    };
    let Some(v) = ed.views.get_mut(shown).filter(|v| v.buffer == entry.buffer) else {
        return;
    };
    let primary = v.sels.primary_index();
    v.sels.set(primary, Selection::at(clamp(text, head)));
    v.layout.set_top(Top::at(entry.top_line.min(text.line_count())));
}

/// A restore placeholder takes the visibility of the buffer it represents.
pub fn hidden(ed: &Editor, buffer: BufferId, defaults: &Defaults) -> bool {
    ed.buffers
        .get(buffer)
        .is_none_or(|b| defaults.visibility(&b.props) != Visibility::Listed)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
