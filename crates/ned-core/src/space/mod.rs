// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Frames showing the same space share its buffers but keep separate windows.
//! The last frame to leave a space supplies its layout for the next switch.
//! A buffer can belong to several spaces. Switching leaves hidden terminals and agents running.

mod commands;
mod layout;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{BufferId, ErrorKind, FrameId, Kinded, SubId, ViewId};
use ned_platform::fs::local::CreationId;
use rustc_hash::{FxHashMap, FxHashSet};

pub use commands::{PICKER, read_kill, still_killable};
pub use layout::{Layout, TabLayout};

use crate::buffer::BufferSpec;
use crate::buffer::kind::{Defaults, SCRATCH};
use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::event::bus::subscribe_with;
use crate::event::{BufferKinds, EventKind, Scope, SubOptions, Subscription};
use crate::option::{OptType, OptValue};
use crate::registry::{RegisterError, Registrar};
use crate::value::{Callback, Handle, RustCallback, Value};
use crate::view::history::{self, HistoryEntry};
use crate::view::tab::Tab;
use crate::view::{ops, side};

crate::declare_options! {
    /// Which buffers the buffer listings show in a space: `shared`, every buffer in every space, the space's
    /// own first; `own`, only the buffers of the frame's space, in `buffer.switch` (`\[buffer.switch]`),
    /// `terminal.switch` and `buffer.list` (`\[buffer.list]`). A space's buffers are those made or shown in it and
    /// those `space.add_buffer` added. `init.lua`: `ned.opt.space.buffers = "own"`.
    pub BUFFERS: Sharing = "space.buffers", default Sharing::Shared, scopes GLOBAL, example Sharing::Own;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Sharing {
    Shared,
    Own,
}

impl Sharing {
    pub fn name(self) -> &'static str {
        match self {
            Sharing::Shared => "shared",
            Sharing::Own => "own",
        }
    }
}

impl OptValue for Sharing {
    fn from_value(v: &Value) -> Option<Self> {
        match v.as_str()? {
            "shared" => Some(Sharing::Shared),
            "own" => Some(Sharing::Own),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        Value::from(self.name())
    }

    fn opt_type() -> OptType {
        OptType::Enum(Arc::from(
            [Sharing::Shared, Sharing::Own].map(|s| Arc::from(s.name())),
        ))
    }
}

pub const MAIN: &str = "main";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SpaceId(u32);

impl SpaceId {
    pub fn number(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SpaceError {
    #[error("No such space")]
    NoSpace,
    #[error("No such frame")]
    NoFrame,
    #[error("No such buffer")]
    NoBuffer,
    #[error("a space needs a name")]
    NoName,
    #[error("A name cannot contain control characters")]
    Control,
    #[error("A space named {0} exists already")]
    Taken(Arc<str>),
    #[error("Attempt to kill the sole space")]
    Sole,
    #[error("This is the buffer's only space. Use space.move_buffer or buffer.kill")]
    LastMembership,
}

impl Kinded for SpaceError {
    fn kind(&self) -> ErrorKind {
        match self {
            SpaceError::NoSpace | SpaceError::NoFrame | SpaceError::NoBuffer => ErrorKind::NotFound,
            SpaceError::NoName | SpaceError::Control => ErrorKind::InvalidArgument,
            SpaceError::Taken(_) | SpaceError::Sole | SpaceError::LastMembership => ErrorKind::Conflict,
        }
    }
}

impl From<SpaceError> for CmdError {
    fn from(err: SpaceError) -> Self {
        CmdError::user(err.to_string())
    }
}

#[derive(Debug)]
struct Space {
    id: SpaceId,
    name: Arc<str>,
    buffers: FxHashSet<BufferId>,
    /// The tabs of the frame that left it last, until a frame shows them again.
    stored: Option<Layout>,
    used: u64,
    worktree: Option<PathBuf>,
    /// A worktree recreated at the same path has a different checkout identity.
    /// Sessions save only the path, so the next visit must recover the identity.
    checkout: Option<(PathBuf, CreationId)>,
}

impl Space {
    fn new(id: SpaceId, name: Arc<str>) -> Space {
        Space {
            id,
            name,
            buffers: FxHashSet::default(),
            stored: None,
            used: 0,
            worktree: None,
            checkout: None,
        }
    }
}

#[derive(Debug)]
struct Spaces {
    /// In creation order; never empty.
    list: Vec<Space>,
    next: u32,
    tick: u64,
    frames: FxHashMap<FrameId, SpaceId>,
    /// The frame that had the focus at the last look: a frame met later shows its space.
    last_frame: Option<FrameId>,
    /// Counts the changes a session records (`session::record` compares it).
    generation: u64,
    /// Includes buffers whose creators will assign their spaces explicitly.
    known: FxHashSet<BufferId>,
    /// Creations at the last adoption. A kill and a creation can leave the buffer count unchanged.
    buffer_creations: u64,
    origins: FxHashMap<BufferId, SpaceId>,
    route: Option<u64>,
}

impl Default for Spaces {
    fn default() -> Self {
        Spaces {
            list: vec![Space::new(SpaceId(0), Arc::from(MAIN))],
            next: 1,
            tick: 0,
            frames: FxHashMap::default(),
            last_frame: None,
            generation: 0,
            known: FxHashSet::default(),
            buffer_creations: 0,
            origins: FxHashMap::default(),
            route: None,
        }
    }
}

impl Spaces {
    fn get(&self, id: SpaceId) -> Option<&Space> {
        self.list.iter().find(|s| s.id == id)
    }

    fn get_mut(&mut self, id: SpaceId) -> Option<&mut Space> {
        self.list.iter_mut().find(|s| s.id == id)
    }

    fn named(&self, name: &str) -> Option<SpaceId> {
        self.list.iter().find(|s| &*s.name == name).map(|s| s.id)
    }

    fn inherited(&self) -> SpaceId {
        self.last_frame
            .and_then(|f| self.frames.get(&f).copied())
            .filter(|id| self.get(*id).is_some())
            .unwrap_or(self.list[0].id)
    }

    fn of(&self, frame: FrameId) -> SpaceId {
        self.frames
            .get(&frame)
            .copied()
            .unwrap_or_else(|| self.inherited())
    }

    fn touch(&mut self, id: SpaceId) {
        self.tick += 1;
        let tick = self.tick;
        if let Some(space) = self.get_mut(id) {
            space.used = tick;
        }
    }

    fn kept_views(&self) -> FxHashSet<ViewId> {
        self.list
            .iter()
            .filter_map(|s| s.stored.as_ref())
            .flat_map(Layout::views)
            .collect()
    }
}

fn state(ed: &Editor) -> Option<&Spaces> {
    ed.ext.get::<Spaces>()
}

fn state_mut(ed: &mut Editor) -> &mut Spaces {
    ed.ext.get_or_default::<Spaces>()
}

/// A hidden layout still owns the views it will restore.
pub(crate) fn keeps_view(ed: &Editor, view: ViewId) -> bool {
    state(ed).is_some_and(|s| {
        s.list
            .iter()
            .filter_map(|space| space.stored.as_ref())
            .any(|layout| layout.contains_view(view))
    })
}

pub fn space_of(ed: &Editor, frame: FrameId) -> SpaceId {
    state(ed).map_or(SpaceId(0), |s| s.of(frame))
}

pub fn ids(ed: &Editor) -> Vec<SpaceId> {
    state(ed).map_or_else(|| vec![SpaceId(0)], |s| s.list.iter().map(|s| s.id).collect())
}

pub fn count(ed: &Editor) -> usize {
    state(ed).map_or(1, |s| s.list.len())
}

pub fn name(ed: &Editor, id: SpaceId) -> Option<Arc<str>> {
    match state(ed) {
        Some(s) => s.get(id).map(|s| Arc::clone(&s.name)),
        None => (id == SpaceId(0)).then(|| Arc::from(MAIN)),
    }
}

pub fn named(ed: &Editor, name: &str) -> Option<SpaceId> {
    match state(ed) {
        Some(s) => s.named(name),
        None => (name == MAIN).then_some(SpaceId(0)),
    }
}

pub fn free_name(ed: &Editor, name: &str) -> String {
    let mut candidate = name.to_owned();
    let mut n = 1;
    while named(ed, &candidate).is_some() {
        n += 1;
        candidate = format!("{name}<{n}>");
    }
    candidate
}

pub fn worktree(ed: &Editor, id: SpaceId) -> Option<PathBuf> {
    state(ed)?.get(id)?.worktree.clone()
}

pub fn for_worktree(ed: &Editor, dir: &Path, checkout: Option<CreationId>) -> Option<SpaceId> {
    let s = state(ed)?;
    s.list
        .iter()
        .find(|space| space.worktree.as_deref() == Some(dir) && same_checkout(space, dir, checkout))
        .map(|space| space.id)
}

/// Fall back to the path if either checkout identity is unknown.
pub fn may_be_checkout(ed: &Editor, id: SpaceId, dir: &Path, checkout: Option<CreationId>) -> bool {
    state(ed)
        .and_then(|s| s.get(id))
        .is_none_or(|space| same_checkout(space, dir, checkout))
}

fn same_checkout(space: &Space, dir: &Path, seen: Option<CreationId>) -> bool {
    let noted = space
        .checkout
        .as_ref()
        .filter(|(at, _)| at == dir)
        .map(|&(_, id)| id);
    noted.zip(seen).is_none_or(|(noted, seen)| noted == seen)
}

pub fn set_worktree(ed: &mut Editor, id: SpaceId, dir: Option<PathBuf>) -> Result<(), SpaceError> {
    let s = state_mut(ed);
    if s.get(id).is_none() {
        return Err(SpaceError::NoSpace);
    }
    for space in &mut s.list {
        if space.id == id {
            if space.worktree != dir {
                space.checkout = None;
            }
            space.worktree.clone_from(&dir);
        } else if space.worktree.is_some() && space.worktree == dir {
            // Keep the checkout ID to distinguish a third worktree at this path.
            space.worktree = None;
        }
    }
    s.generation += 1;
    Ok(())
}

/// Use the linked worktree's own Git directory to distinguish checkouts at the same path.
pub fn set_checkout(ed: &mut Editor, id: SpaceId, checkout: Option<CreationId>) -> Result<(), SpaceError> {
    let space = state_mut(ed)
        .list
        .iter_mut()
        .find(|space| space.id == id)
        .ok_or(SpaceError::NoSpace)?;
    space.checkout = checkout.zip(space.worktree.clone()).map(|(id, dir)| (dir, id));
    Ok(())
}

pub fn shown_buffer(ed: &Editor, id: SpaceId) -> Option<BufferId> {
    if let Some(frame) = preferred_frame(ed, id) {
        let view = crate::view::ops::selected(ed, frame)?;
        return ed.views.get(view).map(|v| v.buffer);
    }
    state(ed)?.get(id)?.stored.as_ref()?.selected_buffer(ed)
}

/// List the current space last, even if it was used most recently.
pub fn by_recency(ed: &Editor, frame: FrameId) -> Vec<SpaceId> {
    let Some(s) = state(ed) else {
        return vec![SpaceId(0)];
    };
    let own = s.of(frame);
    let mut order: Vec<&Space> = s.list.iter().collect();
    order.sort_by_key(|space| (space.id == own, std::cmp::Reverse(space.used)));
    order.into_iter().map(|space| space.id).collect()
}

pub fn frames_showing(ed: &Editor, id: SpaceId) -> Vec<FrameId> {
    ed.frames.keys().filter(|f| space_of(ed, *f) == id).collect()
}

fn preferred_frame(ed: &Editor, id: SpaceId) -> Option<FrameId> {
    let focused = ed.focused_frame().filter(|f| space_of(ed, *f) == id);
    focused.or_else(|| frames_showing(ed, id).into_iter().next())
}

pub fn buffers(ed: &Editor, id: SpaceId) -> Vec<BufferId> {
    let Some(space) = state(ed).and_then(|s| s.get(id)) else {
        return Vec::new();
    };
    ed.buffers
        .iter()
        .map(|(b, _)| b)
        .filter(|b| space.buffers.contains(b))
        .collect()
}

/// The space that first adopted the buffer, while it still holds it.
pub fn origin(ed: &Editor, b: BufferId) -> Option<SpaceId> {
    let id = *state(ed)?.origins.get(&b)?;
    holds(ed, id, b).then_some(id)
}

pub fn holds(ed: &Editor, id: SpaceId, b: BufferId) -> bool {
    state(ed)
        .and_then(|s| s.get(id))
        .is_some_and(|space| space.buffers.contains(&b))
}

/// `None` lets listings show every buffer.
pub fn filter(ed: &Editor, frame: FrameId) -> Option<&FxHashSet<BufferId>> {
    held(ed, frame).filter(|_| own_buffers(ed))
}

pub fn own_buffers(ed: &Editor) -> bool {
    crate::option::opt(ed, BUFFERS, BufferId::default(), ViewId::default()) == Sharing::Own
}

/// In shared mode, the switcher lists these buffers first.
pub fn held(ed: &Editor, frame: FrameId) -> Option<&FxHashSet<BufferId>> {
    held_in(ed, space_of(ed, frame))
}

pub fn held_in(ed: &Editor, id: SpaceId) -> Option<&FxHashSet<BufferId>> {
    state(ed)?.get(id).map(|space| &space.buffers)
}

pub fn only_in(ed: &Editor, id: SpaceId) -> Vec<BufferId> {
    let Some(s) = state(ed) else {
        return Vec::new();
    };
    let elsewhere = |b: &BufferId| s.list.iter().any(|o| o.id != id && o.buffers.contains(b));
    buffers(ed, id).into_iter().filter(|b| !elsewhere(b)).collect()
}

pub fn generation(ed: &Editor) -> u64 {
    state(ed).map_or(0, |s| s.generation)
}

/// Prefer the focused frame's layout, falling back to a stored layout for a hidden space.
pub fn layout(ed: &Editor, id: SpaceId) -> Option<Layout> {
    if let Some(frame) = preferred_frame(ed, id) {
        return Layout::of_frame(ed, frame);
    }
    let stored = state(ed)?.get(id)?.stored.as_ref()?;
    Some(layout::refreshed(ed, stored))
}

pub fn stored_window(ed: &Editor, buffer: BufferId) -> Option<(SpaceId, ViewId)> {
    state(ed)?.list.iter().find_map(|space| {
        if ed.frames.keys().any(|f| space_of(ed, f) == space.id) {
            return None;
        }
        let view = space
            .stored
            .as_ref()?
            .views()
            .into_iter()
            .find(|v| ed.views.get(*v).is_some_and(|v| v.buffer == buffer))?;
        Some((space.id, view))
    })
}

pub fn create(ed: &mut Editor, name: &str) -> Result<SpaceId, SpaceError> {
    let name = valid_name(ed, name)?;
    let s = state_mut(ed);
    let id = SpaceId(s.next);
    s.next += 1;
    s.list.push(Space::new(id, name));
    s.generation += 1;
    ed.queue_event(EventKind::SpaceChanged, None, Vec::new());
    Ok(id)
}

pub fn named_or_create(ed: &mut Editor, name: &str) -> Result<SpaceId, SpaceError> {
    let name = name.trim();
    match named(ed, name) {
        Some(id) => Ok(id),
        None => create(ed, name),
    }
}

fn valid_name(ed: &Editor, name: &str) -> Result<Arc<str>, SpaceError> {
    let name = crate::prompt::clean_name(name).map_err(|_| SpaceError::Control)?;
    if name.is_empty() {
        return Err(SpaceError::NoName);
    }
    if named(ed, name).is_some() {
        return Err(SpaceError::Taken(Arc::from(name)));
    }
    Ok(Arc::from(name))
}

fn name_of(ed: &Editor, id: SpaceId) -> Result<Arc<str>, SpaceError> {
    name(ed, id).ok_or(SpaceError::NoSpace)
}

fn rename_to(ed: &Editor, id: SpaceId, input: &str) -> Result<Arc<str>, SpaceError> {
    let old = name_of(ed, id)?;
    match valid_name(ed, input) {
        Err(SpaceError::Taken(name)) if name == old => Ok(old),
        result => result,
    }
}

pub fn rename(ed: &mut Editor, id: SpaceId, name: &str) -> Result<(), SpaceError> {
    let old = name_of(ed, id)?;
    let name = rename_to(ed, id, name)?;
    if old == name {
        return Ok(());
    }
    let s = state_mut(ed);
    s.get_mut(id).ok_or(SpaceError::NoSpace)?.name = name;
    s.generation += 1;
    ed.queue_event(EventKind::SpaceChanged, None, Vec::new());
    Ok(())
}

pub fn switch(ed: &mut Editor, frame: FrameId, to: SpaceId) -> Result<(), SpaceError> {
    if !ed.frames.contains_key(frame) {
        return Err(SpaceError::NoFrame);
    }
    name_of(ed, to)?;
    meet_frames(ed);
    // A buffer made in the space the frame leaves stays in it.
    adopt(ed);
    let from = space_of(ed, frame);
    if from == to {
        state_mut(ed).touch(to);
        return Ok(());
    }
    let leaving = Layout::of_frame(ed, frame);
    let replaced = state_mut(ed)
        .get_mut(from)
        .and_then(|space| std::mem::replace(&mut space.stored, leaving));
    let mut gone = show(ed, frame, to);
    gone.extend(replaced.map(|l| l.views()).unwrap_or_default());
    let kept = state_mut(ed).kept_views();
    layout::release(ed, &gone, &kept);
    Ok(())
}

/// Closing a frame destroys its views. Restoring its tabs later loses their jump history.
pub(crate) fn frame_closing(ed: &mut Editor, frame: FrameId) {
    meet_frames(ed);
    let id = space_of(ed, frame);
    if frames_showing(ed, id).len() > 1 {
        return;
    }
    let Some(leaving) = Layout::of_frame(ed, frame) else {
        return;
    };
    let replaced = state_mut(ed)
        .get_mut(id)
        .and_then(|space| space.stored.replace(leaving));
    let kept = state_mut(ed).kept_views();
    layout::release(ed, &replaced.map(|l| l.views()).unwrap_or_default(), &kept);
}

/// Pass the returned views from both layouts to [`layout::release`].
fn show(ed: &mut Editor, frame: FrameId, to: SpaceId) -> Vec<ViewId> {
    let entering = entering_layout(ed, frame, to);
    // Avoid recreating a killed `scratch` when all recorded buffers survive.
    let default = entering
        .as_ref()
        .and_then(|l| layout::every_buffer(ed, l))
        .unwrap_or_else(|| scratch(ed, None));
    // Release this layout's claim before restoring its own views.
    let taken = taken_layout(state_mut(ed), to);
    let mut left = layout::lay_out(ed, frame, entering.as_ref(), default);
    left.extend(taken);
    let s = state_mut(ed);
    s.frames.insert(frame, to);
    s.touch(to);
    s.generation += 1;
    note_shown(ed, frame, true);
    left
}

fn taken_layout(s: &mut Spaces, id: SpaceId) -> Vec<ViewId> {
    s.get_mut(id)
        .and_then(|space| space.stored.take())
        .map(|l| l.views())
        .unwrap_or_default()
}

fn entering_layout(ed: &Editor, frame: FrameId, to: SpaceId) -> Option<Layout> {
    if let Some(stored) = state(ed).and_then(|s| s.get(to)).and_then(|s| s.stored.as_ref()) {
        return Some(layout::refreshed(ed, stored));
    }
    let other = frames_showing(ed, to).into_iter().find(|f| *f != frame)?;
    let mut copy = Layout::of_frame(ed, other)?;
    for tab in &mut copy.tabs {
        tab.id = None;
    }
    Some(copy)
}

fn scratch(ed: &mut Editor, except: Option<BufferId>) -> BufferId {
    if let Some(b) = ed.buffers.find(SCRATCH, "scratch").filter(|b| Some(*b) != except) {
        return b;
    }
    let b = ed.create_buffer(BufferSpec::scratch("scratch"));
    ed.queue_event(EventKind::BufferCreated, Some(b), Vec::new());
    b
}

/// Killing a space leaves its buffers alive.
pub fn kill(ed: &mut Editor, id: SpaceId) -> Result<(), SpaceError> {
    name_of(ed, id)?;
    meet_frames(ed);
    let next = state(ed)
        .and_then(|s| {
            s.list
                .iter()
                .filter(|space| space.id != id)
                .max_by_key(|space| space.used)
                .map(|space| space.id)
        })
        .ok_or(SpaceError::Sole)?;
    let mut left = Vec::new();
    for frame in frames_showing(ed, id) {
        left.extend(show(ed, frame, next));
    }
    let kept_buffers = only_in(ed, id);
    let s = state_mut(ed);
    let at = s
        .list
        .iter()
        .position(|space| space.id == id)
        .ok_or(SpaceError::NoSpace)?;
    let gone = s.list.remove(at);
    let target = s.get_mut(next).ok_or(SpaceError::NoSpace)?;
    target.buffers.extend(kept_buffers.iter().copied());
    for b in kept_buffers {
        s.origins.insert(b, next);
    }
    s.frames.retain(|_, shown| *shown != id);
    s.generation += 1;
    left.extend(gone.stored.map(|l| l.views()).unwrap_or_default());
    let kept = s.kept_views();
    layout::release(ed, &left, &kept);
    ed.queue_event(EventKind::SpaceChanged, None, Vec::new());
    Ok(())
}

pub fn add_buffer(ed: &mut Editor, id: SpaceId, b: BufferId) -> Result<bool, SpaceError> {
    if ed.buffers.get(b).is_none() {
        return Err(SpaceError::NoBuffer);
    }
    let s = state_mut(ed);
    let added = s.get_mut(id).ok_or(SpaceError::NoSpace)?.buffers.insert(b);
    s.known.insert(b);
    s.origins.entry(b).or_insert(id);
    if added {
        s.generation += 1;
        ed.queue_event(EventKind::SpaceChanged, None, Vec::new());
    }
    Ok(added)
}

/// Set the first window for a space that no frame shows yet.
pub fn open_on(ed: &mut Editor, id: SpaceId, b: BufferId) -> Result<(), SpaceError> {
    add_buffer(ed, id, b)?;
    let layout = Layout::of_buffer(ed, b);
    set_layout(ed, id, Some(layout))
}

/// Prevent automatic adoption so the creator can assign the buffer's spaces.
pub fn claim(ed: &mut Editor, b: BufferId) {
    state_mut(ed).known.insert(b);
}

pub fn remove_buffer(ed: &mut Editor, id: SpaceId, b: BufferId) -> Result<(), SpaceError> {
    let s = state_mut(ed);
    if s.get(id).is_some_and(|space| space.buffers.contains(&b))
        && !s
            .list
            .iter()
            .any(|space| space.id != id && space.buffers.contains(&b))
    {
        return Err(SpaceError::LastMembership);
    }
    if s.get_mut(id).ok_or(SpaceError::NoSpace)?.buffers.remove(&b) {
        s.generation += 1;
        ed.queue_event(EventKind::SpaceChanged, None, Vec::new());
    }
    let showing: Vec<ViewId> = frames_showing(ed, id)
        .into_iter()
        .filter_map(|f| ed.frames.get(f))
        .flat_map(|f| f.tabs.iter().flat_map(Tab::windows))
        .filter(|v| ed.views.get(*v).is_some_and(|v| v.buffer == b))
        .collect();
    let kept = side::keeps(ed, b);
    for view in showing {
        if kept && side::side_of(ed, view).is_some() {
            let _ = ops::delete(ed, view);
        } else {
            replace_in_window(ed, id, Some(view), b);
        }
    }
    if let Some(mut stored) = state_mut(ed).get_mut(id).and_then(|s| s.stored.take()) {
        let mut closed = Vec::new();
        for tab in &mut stored.tabs {
            if kept {
                layout::remove_panel(ed, &mut tab.config, b, &mut closed);
            }
            for window in tab.config.windows_mut() {
                if layout::shown_buffer(ed, window) != Some(b) {
                    continue;
                }
                let live = window.view.filter(|v| ed.views.contains_key(*v));
                let next = replace_in_window(ed, id, live, b);
                if let Some(buffer) = ed.buffers.get(next) {
                    window.name_buffer(buffer);
                }
                window.selections = vec![(0, None)];
                window.top_line = 0;
                window.region = Default::default();
                window.rectangle = false;
                window.following = None;
                window.output_start = None;
            }
        }
        if let Some(space) = state_mut(ed).get_mut(id) {
            space.stored = Some(stored);
        }
        if !closed.is_empty() {
            let kept = state_mut(ed).kept_views();
            layout::release(ed, &closed, &kept);
        }
    }
    Ok(())
}

fn replace_in_window(ed: &mut Editor, id: SpaceId, view: Option<ViewId>, gone: BufferId) -> BufferId {
    match (replacement(ed, id, view, gone), view) {
        (Ok(entry), Some(view)) => {
            history::show_again(ed, view, &entry);
            entry.buffer
        }
        (Ok(entry), None) => entry.buffer,
        (Err(buffer), Some(view)) => {
            ed.show_buffer(view, buffer);
            buffer
        }
        (Err(buffer), None) => buffer,
    }
}

/// Showing a buffer that left the space would add it back and undo the removal.
fn replacement(
    ed: &mut Editor,
    id: SpaceId,
    view: Option<ViewId>,
    gone: BufferId,
) -> Result<HistoryEntry, BufferId> {
    let candidate = |ed: &Editor, b: BufferId| b != gone && holds(ed, id, b) && ed.buffers.get(b).is_some();
    let recent = view.and_then(|v| ed.views.get(v)).and_then(|v| {
        v.history
            .previous
            .iter()
            .rev()
            .find(|e| candidate(ed, e.buffer))
            .cloned()
    });
    if let Some(entry) = recent {
        return Ok(entry);
    }
    let defaults = Defaults::of(ed);
    let listed = buffers(ed, id)
        .into_iter()
        .find(|b| candidate(ed, *b) && !history::hidden(ed, *b, &defaults));
    Err(listed.unwrap_or_else(|| scratch(ed, Some(gone))))
}

pub fn move_buffer(ed: &mut Editor, from: SpaceId, to: SpaceId, b: BufferId) -> Result<(), SpaceError> {
    name_of(ed, from)?;
    add_buffer(ed, to, b)?;
    if from != to {
        remove_buffer(ed, from, b)?;
    }
    Ok(())
}

/// Assign a restored frame without replacing its layout.
pub fn assign(ed: &mut Editor, frame: FrameId, id: SpaceId) -> Result<(), SpaceError> {
    if !ed.frames.contains_key(frame) {
        return Err(SpaceError::NoFrame);
    }
    name_of(ed, id)?;
    let s = state_mut(ed);
    s.frames.insert(frame, id);
    s.touch(id);
    s.generation += 1;
    let taken = taken_layout(s, id);
    let kept = s.kept_views();
    layout::release(ed, &taken, &kept);
    note_shown(ed, frame, true);
    Ok(())
}

pub fn set_layout(ed: &mut Editor, id: SpaceId, layout: Option<Layout>) -> Result<(), SpaceError> {
    let s = state_mut(ed);
    let replaced = std::mem::replace(&mut s.get_mut(id).ok_or(SpaceError::NoSpace)?.stored, layout);
    s.generation += 1;
    let kept = s.kept_views();
    layout::release(ed, &replaced.map(|l| l.views()).unwrap_or_default(), &kept);
    Ok(())
}

/// A restored buffer inherits all its placeholder's spaces, even if focus changed during loading.
pub fn replace_buffer(ed: &mut Editor, old: BufferId, new: BufferId) {
    let s = state_mut(ed);
    s.known.insert(new);
    if let Some(origin) = s.origins.remove(&old) {
        s.origins.insert(new, origin);
    }
    let mut replaced = false;
    for space in &mut s.list {
        if space.buffers.remove(&old) {
            space.buffers.insert(new);
            replaced = true;
        }
    }
    if replaced {
        s.generation += 1;
        ed.queue_event(EventKind::SpaceChanged, None, Vec::new());
    }
}

fn meet_frames(ed: &mut Editor) {
    let known = state(ed).is_some_and(|s| {
        s.frames.len() == ed.frames.len() && ed.frames.keys().all(|f| s.frames.contains_key(&f))
    });
    if !known {
        let frames: Vec<FrameId> = ed.frames.keys().collect();
        let s = state_mut(ed);
        // The previously focused frame may be among those about to be forgotten.
        let inherited = s.inherited();
        s.frames.retain(|f, _| frames.contains(f));
        for frame in frames {
            s.frames.entry(frame).or_insert(inherited);
        }
    }
    let focused = ed.focused_frame();
    state_mut(ed).last_frame = focused;
}

/// Skip prompt previews so browsing a buffer list does not change membership.
fn note_shown(ed: &mut Editor, frame: FrameId, all: bool) {
    let Some(f) = ed.frames.get(frame).filter(|f| all || f.echo.prompts.is_empty()) else {
        return;
    };
    let tabs = if all {
        &f.tabs[..]
    } else {
        f.tab().map_or(&[][..], std::slice::from_ref)
    };
    let shown: Vec<BufferId> = tabs
        .iter()
        .flat_map(Tab::windows)
        .filter_map(|v| ed.views.get(v).map(|v| v.buffer))
        .collect();
    let id = space_of(ed, frame);
    let s = state_mut(ed);
    let Some(space) = s.get_mut(id) else {
        return;
    };
    let mut joined = false;
    for b in shown {
        joined |= space.buffers.insert(b);
    }
    if joined {
        s.generation += 1;
        ed.queue_event(EventKind::SpaceChanged, None, Vec::new());
    }
}

/// Hidden terminals and agents can start without a `buffer.created` event.
fn adopt(ed: &mut Editor) {
    let created = ed.buffers.creation_count();
    if state(ed).is_some_and(|s| s.buffer_creations == created && s.known.len() == ed.buffers.len()) {
        return;
    }
    let target = ed.focused_frame().map(|f| space_of(ed, f));
    let Editor { buffers, ext, .. } = ed;
    let Spaces {
        list,
        known,
        buffer_creations,
        origins,
        generation,
        ..
    } = ext.get_or_default::<Spaces>();
    known.retain(|b| buffers.get(*b).is_some());
    let target = target.unwrap_or(list[0].id);
    let Some(space) = list.iter_mut().find(|s| s.id == target) else {
        return;
    };
    *buffer_creations = created;
    let mut joined = false;
    for (b, buffer) in buffers.iter() {
        if known.insert(b) && !buffer.props.is_internal() {
            origins.entry(b).or_insert(target);
            joined |= space.buffers.insert(b);
        }
    }
    if joined {
        *generation += 1;
        ed.queue_event(EventKind::SpaceChanged, None, Vec::new());
    }
}

/// Check the route epoch to avoid allocating on every typed character.
fn after_change(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let epoch = ed.route().load();
    let unchanged = state(ed).is_some_and(|s| s.route == Some(epoch) && s.frames.len() == ed.frames.len());
    if !unchanged {
        meet_frames(ed);
        let frames: Vec<FrameId> = ed.frames.keys().collect();
        for frame in frames {
            note_shown(ed, frame, false);
        }
        state_mut(ed).route = Some(epoch);
    }
    adopt(ed);
    Ok(Value::Nil)
}

fn buffer_created(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    // The buffer may have been killed while its creation event was queued.
    let Some(internal) = ed.buffers.get(*b).map(|buffer| buffer.props.is_internal()) else {
        return Ok(Value::Nil);
    };
    meet_frames(ed);
    let id = ed.focused_frame().map_or(SpaceId(0), |f| space_of(ed, f));
    if state_mut(ed).known.insert(*b) && !internal {
        let _ = add_buffer(ed, id, *b);
    }
    Ok(Value::Nil)
}

/// Adopt terminals as their mode is set, before another command can switch spaces.
fn mode_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    adopt(cx.editor());
    Ok(Value::Nil)
}

fn buffer_killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let s = state_mut(cx.editor());
    s.known.remove(b);
    s.origins.remove(b);
    let mut left = false;
    for space in &mut s.list {
        left |= space.buffers.remove(b);
    }
    if left {
        s.generation += 1;
        cx.editor().queue_event(EventKind::SpaceChanged, None, Vec::new());
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.editor().ext.get_or_default::<Spaces>();
    commands::install(reg)?;
    let watched: [(EventKind, RustCallback); 6] = [
        (EventKind::CommandPost, std::rc::Rc::new(after_change)),
        (EventKind::LayoutChanged, std::rc::Rc::new(after_change)),
        // A frame the window manager focuses runs no command: the next new frame shows its space.
        (EventKind::FocusChanged, std::rc::Rc::new(after_change)),
        (EventKind::BufferCreated, std::rc::Rc::new(buffer_created)),
        (EventKind::BufferModeChanged, std::rc::Rc::new(mode_changed)),
        (EventKind::BufferKilled, std::rc::Rc::new(buffer_killed)),
    ];
    let unit = reg.unit();
    // Global subscriptions skip terminals and logs by default.
    let every_buffer = SubOptions {
        kinds: Some(BufferKinds::all()),
        about: None,
    };
    for (kind, callback) in watched {
        let subscription = Subscription {
            id: SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(callback),
            owner: unit,
        };
        subscribe_with(reg, subscription, every_buffer.clone());
    }
    Ok(())
}
