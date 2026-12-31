// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use ned_base::trace::PanicReport;
use ned_base::{BufferId, FrameId, Pos, PromptId, ViewId, defer_drop};
use ned_display::{CorePhase, MetricsTable, RouteEpoch};
use ned_layout::LayoutParams;
use ned_text::{ChangeSet, SelectionSet};
use rustc_hash::FxHashSet;
use slotmap::SlotMap;
use smallvec::SmallVec;

use crate::buffer::name::{
    DerivedName, NameBase, components, counter, unique_name, unique_name_in, uniquify, without_suffix,
};
use crate::buffer::{Buffer, BufferFlags, BufferKind, BufferSpec};
use crate::command::def::CmdError;
use crate::command::history::CommandLoop;
use crate::diagnostics::store::{DiagnosticsStore, Severity};
use crate::edit::open_tx::{EditError, OpenTx, TxOwner, TxSpec};
use crate::event::bus::{EventQueue, QueuedEvent};
use crate::event::kinds::EventKind;
use crate::ext::Extensions;
use crate::kill::KillRing;
use crate::project::ProjectCache;
use crate::prompt::Prompt;
use crate::prompt::echo::EchoArea;
use crate::prompt::messages::Messages;
use crate::redisplay::Dirty;
use crate::registry::{RegisterError, Registrar, Registry};
use crate::runtime::timer::Timers;
use crate::select::marks::GlobalMarkRing;
use crate::unit::UnitLedger;
use crate::value::Value;
use crate::view::frame::Frame;
use crate::view::tab::Tab;
use crate::view::view::{View, ViewRole};

const MESSAGES_MODE: &str = "message-log";

const MESSAGES_KIND: &str = "messages";

/// All input routing changes must go through [`Editor::routing_changed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RouteChange {
    Focus,
    Window,
    Buffer,
    ModalState,
    Prompt,
    Transient,
    MacroRecording,
    Keymap,
    /// Replayed input aimed at a terminal view was queued (`replay_pending`).
    Replay,
    /// A command took the keyboard for its picker, or no longer has it ([`crate::command::lookup`]).
    Lookup,
}

/// Safe mode skips user startup files. Bare mode (`-Q`) also skips persistent state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StartupInfo {
    pub safe: bool,
    pub bare: bool,
}

impl StartupInfo {
    pub fn user_code(self) -> bool {
        !self.safe && !self.bare
    }
}

#[derive(Default)]
pub struct Buffers {
    map: SlotMap<BufferId, Buffer>,
    /// Slot reuse means `map` order can differ from creation order.
    order: BTreeMap<u64, BufferId>,
    next: u64,
    names: HashMap<Arc<str>, BufferId>,
    /// The buffer index checks only these buffers at the end of each batch.
    touched: Affected<BufferId>,
    listing_changes: Option<Affected<BufferId>>,
    renamed: Vec<(BufferId, Arc<str>, Arc<str>)>,
    external_names: FxHashSet<Arc<str>>,
    session_numbers: HashMap<Arc<str>, u64>,
}

#[derive(Clone, Debug)]
pub enum Affected<K> {
    All,
    Keys(FxHashSet<K>),
}

impl<K> Default for Affected<K> {
    fn default() -> Self {
        Self::Keys(FxHashSet::default())
    }
}

impl<K: Eq + std::hash::Hash> Affected<K> {
    pub fn insert(&mut self, key: K) {
        if let Self::Keys(keys) = self {
            keys.insert(key);
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Keys(keys) if keys.is_empty())
    }
}

impl fmt::Debug for Buffers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Buffers")
            .field("len", &self.map.len())
            .finish_non_exhaustive()
    }
}

impl Buffers {
    pub fn get(&self, id: BufferId) -> Option<&Buffer> {
        self.map.get(id)
    }

    pub fn get_mut(&mut self, id: BufferId) -> Option<&mut Buffer> {
        self.touch(id);
        self.map.get_mut(id)
    }

    /// Borrow two distinct buffers, marking both for the next index update.
    pub fn pair_mut(&mut self, a: BufferId, b: BufferId) -> Option<[&mut Buffer; 2]> {
        self.touch(a);
        self.touch(b);
        self.map.get_disjoint_mut([a, b])
    }

    pub fn by_name(&self, name: &str) -> Option<BufferId> {
        self.names.get(name).copied()
    }

    /// A tool can find `Help<2>` even when a file holds the name `Help`.
    pub fn find(&self, kind: &str, title: &str) -> Option<BufferId> {
        self.find_matching(title, |b| *b.props.kind == *kind)
    }

    pub fn find_matching(&self, title: &str, matches: impl Fn(&Buffer) -> bool) -> Option<BufferId> {
        self.by_name(title)
            .filter(|&id| self.get(id).is_some_and(&matches))
            .or_else(|| {
                self.iter()
                    .find(|(_, b)| matches(b) && without_suffix(b.name()) == title)
                    .map(|(id, _)| id)
            })
    }

    fn free_name(&self, title: &str, dir: &std::path::Path, except: Option<BufferId>) -> Arc<str> {
        let taken = |n: &str| self.names.contains_key(n) || self.external_names.contains(n);
        if !taken(title) {
            return Arc::from(title);
        }
        let others: Vec<Vec<String>> = self
            .map
            .iter()
            .filter(|(id, b)| Some(*id) != except && without_suffix(b.name()) == title)
            .map(|(_, b)| components(&b.dir))
            .collect();
        unique_name_in(title, dir, &others, taken)
    }

    /// Creation order, subject to session restore.
    pub fn iter(&self) -> impl Iterator<Item = (BufferId, &Buffer)> {
        self.order
            .values()
            .filter_map(|&id| self.map.get(id).map(|b| (id, b)))
    }

    /// Unordered. Marks all buffers touched.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (BufferId, &mut Buffer)> {
        self.touch_all();
        self.map.iter_mut()
    }

    pub(crate) fn take_touched(&mut self) -> Affected<BufferId> {
        std::mem::take(&mut self.touched)
    }

    fn touch(&mut self, id: BufferId) {
        let limit = self.map.len().max(64);
        for batch in std::iter::once(&mut self.touched).chain(self.listing_changes.iter_mut()) {
            batch.insert(id);
            if matches!(batch, Affected::Keys(ids) if ids.len() > limit) {
                *batch = Affected::All;
            }
        }
    }

    fn touch_all(&mut self) {
        self.touched = Affected::All;
        if let Some(changes) = &mut self.listing_changes {
            *changes = Affected::All;
        }
    }

    /// Takes changes since the visible buffer list last updated. Showing it starts with all rows.
    pub fn listing_changes(&mut self, visible: bool) -> Affected<BufferId> {
        if visible {
            self.listing_changes
                .replace(Affected::default())
                .unwrap_or(Affected::All)
        } else {
            self.listing_changes = None;
            Affected::default()
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub(crate) fn creation_count(&self) -> u64 {
        self.next
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Makes the name unique but leaves mode activation and `buffer.created` to the caller.
    pub fn create(&mut self, spec: BufferSpec) -> BufferId {
        let name = self.free_name(&spec.name, &spec.dir, None);
        let created = self.next;
        self.next += 1;
        let id = self
            .map
            .insert_with_key(|id| Buffer::new(id, created, Arc::clone(&name), spec));
        self.order.insert(created, id);
        self.names.insert(name, id);
        self.touch(id);
        id
    }

    /// Transfer a placeholder's reserved name to the buffer that will replace it.
    pub(crate) fn swap_titles(&mut self, a: BufferId, b: BufferId) {
        let Some([first, second]) = self.map.get_disjoint_mut([a, b]) else {
            return;
        };
        let old = first.name().clone();
        first.set_name(second.name().clone());
        second.set_name(old);
        self.names.insert(first.name().clone(), a);
        self.names.insert(second.name().clone(), b);
        self.touch(a);
        self.touch(b);
    }

    pub(crate) fn take_place(&mut self, b: BufferId, p: BufferId) {
        let (Some(mine), Some(theirs)) = (self.map.get(b), self.map.get(p)) else {
            return;
        };
        let (mine, theirs) = (mine.created(), theirs.created());
        if theirs >= mine {
            return;
        }
        for (id, created) in [(b, theirs), (p, mine)] {
            self.map[id].set_created(created);
            self.order.insert(created, id);
            self.touch(id);
        }
        if let Some(changes) = &mut self.listing_changes {
            *changes = Affected::All;
        }
    }

    /// Restore session order even though visible buffers were created first. First occurrence wins.
    pub(crate) fn order_as(&mut self, ids: &[BufferId]) {
        let mut seen = FxHashSet::default();
        let ids: Vec<BufferId> = ids
            .iter()
            .copied()
            .filter(|&id| self.map.contains_key(id) && seen.insert(id))
            .collect();
        let mut places: Vec<u64> = ids.iter().map(|&id| self.map[id].created()).collect();
        places.sort_unstable();
        for (id, created) in ids.into_iter().zip(places) {
            self.map[id].set_created(created);
            self.order.insert(created, id);
        }
        self.touch_all();
    }

    pub fn visiting(&self, path: &std::path::Path) -> Option<BufferId> {
        self.iter().find_map(|(id, b)| {
            let file = b.file.as_ref()?;
            (file.path == path || file.canonical.as_deref() == Some(path)).then_some(id)
        })
    }

    /// Renaming can also change namesakes. A listing resumes automatic naming on navigation.
    pub fn rename(&mut self, id: BufferId, name: &str) -> Option<Arc<str>> {
        let buffer = self.map.get_mut(id)?;
        let base = buffer.ext.remove::<NameBase>();
        buffer.ext.remove::<DerivedName>();
        let named = self.give_name(id, name, false);
        if let Some(base) = base {
            uniquify(self, &base.title);
        }
        named
    }

    /// Protect an external session's provisional title without consuming a number.
    pub fn hold_external(&mut self, base: &str) -> Arc<str> {
        let name = self.available_session_name(base);
        self.external_names.insert(name.clone());
        name
    }

    pub fn reserve_external(&mut self, base: &str) -> Arc<str> {
        let name = self.next_session_name(base);
        self.external_names.insert(name.clone());
        name
    }

    pub fn release_external(&mut self, name: &str) {
        if self.external_names.remove(name) {
            self.release(name);
        }
    }

    pub(crate) fn reserved(&self, name: &str) -> bool {
        self.external_names.contains(name)
    }

    /// A provisional project title must not consume a session number.
    pub fn available_session_name(&self, base: &str) -> Arc<str> {
        let mut last = self.session_numbers.get(base).copied().unwrap_or_default();
        loop {
            last = last.checked_add(1).unwrap_or(1);
            let name: Arc<str> = if last == 1 {
                Arc::from(base)
            } else {
                format!("{base}<{last}>").into()
            };
            if !self.names.contains_key(&name) && !self.external_names.contains(&name) {
                return name;
            }
        }
    }

    /// Allocate in creation order. Never aim an old terminal reference at a newer session.
    pub fn next_session_name(&mut self, base: &str) -> Arc<str> {
        let name = self.available_session_name(base);
        let n = if &*name == base { 1 } else { counter(&name) };
        self.session_numbers.insert(Arc::from(base), n);
        name
    }

    pub fn pending_session_name(&mut self, id: BufferId, name: Arc<str>, explicit: bool) {
        if let Some(b) = self.get_mut(id) {
            b.ext.insert(crate::buffer::name::Automatic {
                name,
                derived: false,
                parent: None,
            });
            b.ext.insert(crate::buffer::name::PendingName { explicit });
        }
    }

    /// Number concurrent launches together, in launch order. Provisional titles can
    /// trade places. Explicit names and renames during discovery stay reserved.
    pub fn resolve_session_names(&mut self, launches: &[(BufferId, String)]) {
        use crate::buffer::name::PendingName;

        for (id, _) in launches {
            if let Some(buffer) = self.map.get(*id)
                && buffer.ext.get::<PendingName>().is_some_and(|name| !name.explicit)
            {
                self.names.remove(buffer.name());
            }
        }
        let mut renames = Vec::new();
        for (id, base) in launches {
            // A shell closed during discovery still used its number.
            let name = if self.by_name(base) == Some(*id) {
                Arc::from(base.as_str())
            } else {
                self.next_session_name(base)
            };
            self.remember_session_name(*id, name.clone());
            if self
                .map
                .get_mut(*id)
                .and_then(|buffer| buffer.ext.remove::<PendingName>())
                .is_some_and(|name| !name.explicit)
            {
                renames.push((*id, name));
            }
        }
        self.rename_all(&renames);
    }

    pub fn remember_session_name(&mut self, id: BufferId, name: Arc<str>) {
        let n = self
            .session_numbers
            .entry(Arc::from(without_suffix(&name)))
            .or_default();
        *n = (*n).max(counter(&name));
        if let Some(b) = self.get_mut(id) {
            b.ext.insert(crate::buffer::name::Automatic {
                name,
                derived: false,
                parent: None,
            });
        }
    }

    /// Use the visited path, independent of the configurable working directory.
    pub fn name_from_path(&mut self, id: BufferId, title: &str, path: &Path) {
        self.name_from_parent(id, title, path.parent().unwrap_or(path));
    }

    pub(crate) fn name_from_parent(&mut self, id: BufferId, title: &str, parent: &Path) {
        let Some(buffer) = self.map.get_mut(id) else {
            return;
        };
        let old_name = Arc::clone(buffer.name());
        buffer.ext.remove::<crate::buffer::name::Automatic>();
        buffer.ext.remove::<DerivedName>();
        let old = buffer.ext.insert(NameBase {
            title: Arc::from(title),
            parent: parent.to_owned(),
        });
        uniquify(self, title);
        if let Some(old) = old
            && old.title.as_ref() != title
            && old.title != old_name
        {
            uniquify(self, &old.title);
        }
    }

    /// For an explicit rename or pending session, update the reset name only.
    pub fn rename_derived(&mut self, id: BufferId, name: &str) -> Option<Arc<str>> {
        let b = self.get_mut(id)?;
        if let Some(auto) = b.ext.get_mut::<crate::buffer::name::Automatic>() {
            auto.name = Arc::from(name);
            auto.derived = true;
            return Some(b.name().clone());
        }
        b.ext.insert(DerivedName(Arc::from(name)));
        self.give_name(id, name, true)
    }

    pub(crate) fn give_name(&mut self, id: BufferId, name: &str, numbered: bool) -> Option<Arc<str>> {
        self.touch(id);
        let (old, dir) = self.map.get(id).map(|b| (Arc::clone(b.name()), b.dir.clone()))?;
        self.names.remove(&old);
        let name = if numbered {
            unique_name(name, |n| {
                self.names.contains_key(n) || self.external_names.contains(n)
            })
        } else {
            self.free_name(name, &dir, Some(id))
        };
        self.names.insert(Arc::clone(&name), id);
        self.map.get_mut(id)?.set_name(Arc::clone(&name));
        if name != old {
            self.renamed.push((id, old.clone(), name.clone()));
            self.release(&old);
        }
        Some(name)
    }

    /// Close gaps in numbered names and let file and directory buffers reclaim shorter names.
    fn release(&mut self, freed: &str) {
        let (base, n) = (without_suffix(freed), counter(freed));
        // A name told apart by its directories is no one else's to take.
        let numbered = base == freed || n > 1;
        let heir = self
            .map
            .iter()
            .filter(|(_, b)| b.ext.get::<DerivedName>().is_some_and(|d| *d.0 == *base))
            .map(|(id, b)| (id, counter(b.name())))
            .filter(|(_, held)| numbered && *held > n)
            .min_by_key(|(_, held)| *held)
            .map(|(id, _)| id);
        if let Some(heir) = heir {
            self.give_name(heir, freed, true);
        }
        uniquify(self, freed);
        if let Some((title, _)) = crate::buffer::name::split_context(freed) {
            // A literal title can occupy the shortest proposal for a different group.
            uniquify(self, title);
        }
    }

    /// Apply together so intermediate names cannot clash.
    pub(crate) fn rename_all(&mut self, renames: &[(BufferId, Arc<str>)]) {
        for (id, _) in renames {
            if let Some(buffer) = self.map.get(*id) {
                self.names.remove(buffer.name());
            }
        }
        let mut freed = Vec::new();
        for (id, wanted) in renames {
            let name = unique_name(wanted, |n| {
                self.names.contains_key(n) || self.external_names.contains(n)
            });
            if let Some(buffer) = self.map.get_mut(*id) {
                self.names.insert(Arc::clone(&name), *id);
                if buffer.name() != &name {
                    freed.push(buffer.name().clone());
                    self.renamed.push((*id, buffer.name().clone(), name.clone()));
                    buffer.set_name(name);
                    self.touch(*id);
                }
            }
        }
        for title in freed {
            if !self.names.contains_key(&title) {
                self.release(&title);
            }
        }
    }

    fn remove(&mut self, id: BufferId) -> Option<Buffer> {
        self.touch(id);
        let buffer = self.map.remove(id)?;
        self.order.remove(&buffer.created());
        self.names.remove(buffer.name());
        self.release(buffer.name());
        Some(buffer)
    }
}

pub struct Editor {
    pub buffers: Buffers,
    pub views: SlotMap<ViewId, View>,
    pub frames: SlotMap<FrameId, Frame>,
    /// The core's shared grid for window operations that can change focus before redisplay.
    pub(crate) shared_metrics: Option<Arc<ArcSwap<MetricsTable>>>,
    pub prompts: SlotMap<PromptId, Prompt>,
    pub reg: Registry,
    pub units: UnitLedger,
    pub kill: KillRing,
    pub jumps: GlobalMarkRing,
    pub cmdloop: CommandLoop,
    pub timers: Timers,
    pub messages: Messages,
    pub diagnostics: DiagnosticsStore,
    pub projects: ProjectCache,
    pub ext: Extensions,
    events: EventQueue,
    dirty: Dirty,
    route: RouteEpoch,
    input_generation: u64,
    bindings: u64,
    phase: CorePhase,
    pending_flush: SmallVec<[BufferId; 2]>,
    /// Buffers with an open transaction.
    open: SmallVec<[BufferId; 2]>,
    /// Only `external::apply` may open `Terminal` transactions.
    pub(crate) external_applies: u32,
    /// A contained panic happened. Saving still works.
    tainted: bool,
    /// Remember the panic so the outer boundary won't report it again.
    contained: Option<PanicReport>,
}

impl fmt::Debug for Editor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Editor")
            .field("buffers", &self.buffers)
            .field("views", &self.views.len())
            .field("frames", &self.frames.len())
            .field("reg", &self.reg)
            .finish_non_exhaustive()
    }
}

impl Editor {
    pub fn new(route: RouteEpoch) -> Self {
        Self {
            buffers: Buffers::default(),
            views: SlotMap::with_key(),
            frames: SlotMap::with_key(),
            shared_metrics: None,
            prompts: SlotMap::with_key(),
            reg: Registry::default(),
            units: UnitLedger::default(),
            kill: KillRing::default(),
            jumps: GlobalMarkRing::default(),
            cmdloop: CommandLoop::default(),
            timers: Timers::default(),
            messages: Messages::default(),
            diagnostics: DiagnosticsStore::default(),
            projects: ProjectCache::default(),
            ext: Extensions::default(),
            events: EventQueue::default(),
            dirty: Dirty::default(),
            route,
            input_generation: 0,
            bindings: 0,
            phase: CorePhase::Starting,
            pending_flush: SmallVec::new(),
            open: SmallVec::new(),
            external_applies: 0,
            tainted: false,
            contained: None,
        }
    }

    /// Records a routing-relevant mutation. The route epoch must advance *first*, so the UI stops
    /// bypassing the core for terminal keys before the change takes effect.
    pub fn routing_changed(&mut self, why: RouteChange) {
        self.route.bump();
        if why == RouteChange::Focus {
            self.note_input();
            if !self.prompts.is_empty() {
                crate::prompt::buffer::focus_changed(self);
            }
        }
        if matches!(why, RouteChange::Window | RouteChange::Prompt) {
            self.dirty.geometry = true;
        }
    }

    /// Advances on typing, pointer presses, scrolling and focus changes, even when no command runs.
    pub fn input_generation(&self) -> u64 {
        self.input_generation
    }

    pub(crate) fn note_input(&mut self) {
        self.input_generation = self.input_generation.wrapping_add(1);
    }

    /// Key conflicts are rechecked after the batch.
    pub fn bindings_changed(&mut self) {
        self.bindings += 1;
        self.routing_changed(RouteChange::Keymap);
        crate::keymap::leader::refresh_terminal(self);
    }

    pub fn bindings_generation(&self) -> u64 {
        self.bindings
    }

    /// Maps pending edits into derived structures and all views, including the issuing view.
    /// Flush before moving its selections by hand.
    pub fn flush(&mut self, b: BufferId) {
        if let Some(pending) = self.take_pending(b) {
            self.map_derived(b, &pending);
        }
    }

    pub(crate) fn take_pending(&mut self, b: BufferId) -> Option<ChangeSet> {
        let tx = self.buffers.get_mut(b)?.open_tx_mut()?;
        if tx.pending().is_empty() {
            return None;
        }
        let pending = tx.take_pending();
        self.pending_flush.retain(|x| *x != b);
        Some(pending)
    }

    /// Reads before the first pending edit can skip building the change set.
    pub fn flush_for(&mut self, b: BufferId, r: Range<Pos>) {
        crate::edit::flush_reaching(self, b, &r);
    }

    pub fn route(&self) -> &RouteEpoch {
        &self.route
    }

    /// The UI defers the first frame until startup completes or the first-frame deadline expires.
    pub fn phase(&self) -> CorePhase {
        self.phase
    }

    pub fn state_dir(&self) -> Option<&Path> {
        if self.bare() {
            return None;
        }
        Some(self.ext.get::<ned_platform::dirs::Dirs>()?.state())
    }

    pub fn ending(&self) -> bool {
        self.phase == CorePhase::Exiting
    }

    /// Once input closes, no new edit can be kept, even from a command that was already running.
    pub(crate) fn may_change(&self, b: BufferId) -> Result<(), EditError> {
        if self.ending() {
            let buffer = self.buffers.get(b).ok_or(EditError::NoBuffer)?;
            return Err(EditError::ReadOnly(Arc::from(format!(
                "The editor is ending. Cannot edit {}",
                buffer.name()
            ))));
        }
        Ok(())
    }

    pub fn bare(&self) -> bool {
        self.ext.get::<StartupInfo>().is_some_and(|info| info.bare)
    }

    /// Startup can finish after exit begins. Never reopen an exiting editor.
    pub fn set_phase(&mut self, phase: CorePhase) {
        if !self.ending() {
            self.phase = phase;
            if self.ending() {
                for (_, buffer) in self.buffers.iter() {
                    crate::session::restore::stop(buffer);
                }
            }
        }
    }

    pub fn start(&mut self, dir: PathBuf, size_px: (u32, u32), scale: f32) -> FrameId {
        let messages = self.create_singleton(BufferSpec::log("Messages").tool(MESSAGES_KIND));
        // There is no selected window until the first document has opened.
        if let Some(buffer) = self.buffers.get_mut(messages) {
            buffer.dir.clone_from(&dir);
        }
        // No activation is needed before the first subscriber can see the buffer.
        if let Some(mode) = self.reg.modes.id(MESSAGES_MODE)
            && let Some(buffer) = self.buffers.get_mut(messages)
        {
            buffer.major = mode;
            crate::modal::initial::assign(self, messages);
        }
        self.messages.buffer = Some(messages);
        let document = crate::files::context::initial_document(self, dir);
        self.create_frame(document, size_px, scale)
    }

    /// Prompt and terminal owners choose their own initial state.
    pub fn create_buffer(&mut self, mut spec: BufferSpec) -> BufferId {
        if spec.dir.as_os_str().is_empty()
            && let Some(view) = self
                .focused_frame()
                .and_then(|f| crate::view::ops::selected(self, f))
        {
            spec.dir = crate::view::buffer_dir(self, view);
        }
        let owned = matches!(spec.kind, BufferKind::Prompt(_) | BufferKind::Terminal(_));
        let id = self.buffers.create(spec);
        crate::decor::rank_new(self, id);
        if !owned {
            crate::modal::initial::assign(self, id);
        }
        id
    }

    /// Split views share the buffer's line layout cache.
    pub fn create_view(&mut self, buffer: BufferId, role: ViewRole, head: Pos) -> ViewId {
        let sibling = self
            .views
            .values()
            .find(|v| v.buffer == buffer)
            .map(|v| v.layout.layouts());
        let id = self
            .views
            .insert_with_key(|id| View::new(id, buffer, role, head, LayoutParams::default()));
        if let Some(store) = sibling {
            self.views[id].layout.share_layouts(store);
        }
        if self
            .buffers
            .get(buffer)
            .is_some_and(crate::session::restore::inherits_directory)
            && let Some(origin) = self
                .focused_frame()
                .and_then(|f| crate::view::ops::selected(self, f))
        {
            self.views[id].inherited_dir = Some(crate::view::buffer_dir(self, origin));
        }
        id
    }

    /// Check every buffer because a window may have shown several.
    pub(crate) fn view_closed(&mut self, view: ViewId) {
        for (_, buffer) in self.buffers.iter_mut() {
            buffer.derived().decor.forget_view(view);
        }
    }

    /// Mark the selected window as recently used so LRU displays prefer later splits.
    pub fn create_frame(&mut self, buffer: BufferId, size_px: (u32, u32), scale: f32) -> FrameId {
        let view = self.create_view(buffer, ViewRole::Window, 0);
        let mode_line = crate::redisplay::modeline::global(self);
        let mode_line_padding = crate::redisplay::modeline::padding(self);
        let mode_line_gap = crate::redisplay::modeline::gap(self);
        let frame = self.frames.insert_with_key(|id| Frame {
            id,
            attachment: 0,
            pop_origin: None,
            tabs: vec![Tab::new(None, view)],
            current: 0,
            echo: EchoArea::default(),
            floats: Vec::new(),
            size_px,
            scale,
            focused: true,
            metrics: None,
            minimize: 0,
            raise: 0,
            mode_line,
            opts: crate::option::OptionCell::default(),
            mode_line_padding,
            mode_line_gap,
        });
        crate::view::ops::note_selected(self, view);
        self.routing_changed(RouteChange::Window);
        frame
    }

    pub fn frame_showing(&self, view: ViewId) -> Option<FrameId> {
        self.frames.iter().find_map(|(id, frame)| {
            let prompt = |p: &PromptId| self.prompts.get(*p).is_some_and(|p| p.view == view);
            (frame.tabs.iter().any(|t| t.shows(view))
                || frame.floats.iter().any(|f| f.view == view)
                || frame.echo.prompts.iter().any(prompt))
            .then_some(id)
        })
    }

    /// A parked frame may be first in `frames`. Prefer the last focused attached frame.
    pub fn focused_frame(&self) -> Option<FrameId> {
        crate::server::current(self).or_else(|| crate::server::parked(self))
    }

    pub fn focused_view(&self, frame: FrameId) -> Option<ViewId> {
        let frame = self.frames.get(frame)?;
        frame
            .echo
            .prompts
            .last()
            .filter(|_| !frame.echo.away)
            .and_then(|p| self.prompts.get(*p))
            .map(|p| p.view)
            .or_else(|| frame.tab().map(|t| t.selected))
    }

    /// Prompts and side windows may redirect the request. Move point in the returned view.
    pub fn show_buffer(&mut self, view: ViewId, buffer: BufferId) -> ViewId {
        let Some(v) = self.views.get(view) else {
            return view;
        };
        let Some(destination) = self.buffers.get(buffer) else {
            return view;
        };
        if v.role == ViewRole::Prompt && !matches!(destination.kind, BufferKind::Prompt(_)) {
            tracing::warn!(
                target: "ned_core",
                "a buffer was shown in a prompt's view; showing it in its window"
            );
            return match crate::prompt::launch::origin_window(self, view) {
                Some(window) => self.show_buffer(window, buffer),
                None => view,
            };
        }
        if v.buffer == buffer {
            return view;
        }
        let attach = destination
            .ext
            .get::<crate::term::CopyView>()
            .map(|copy| copy.attach);
        let inherited_dir = self.panel_dir(buffer, view);
        if let Some(main) = crate::view::side::rerouted(self, view, buffer) {
            let shown = self.show_buffer(main, buffer);
            self.set_panel_dir(shown, buffer, inherited_dir);
            let _ = crate::view::ops::select(self, shown);
            return shown;
        }
        let old = v.buffer;
        self.routing_changed(RouteChange::Buffer);
        self.flush(old);
        self.flush(buffer);
        let start = self
            .buffers
            .get_mut(buffer)
            .and_then(|b| b.last_sels.take())
            .unwrap_or_else(|| SelectionSet::new(0));
        let Some(v) = self.views.get_mut(view) else {
            return view;
        };
        let left = std::mem::replace(&mut v.sels, start);
        v.buffer = buffer;
        v.quit_to = None;
        v.inherited_dir = inherited_dir;
        v.refused_file = None;
        v.layout.set_top(ned_layout::Top::default());
        // The visible range belongs to the old buffer. Clearing it lets the next window redisplay queue
        // `view.visible_range` for the new buffer even when its lines and version match.
        v.visible = None;
        if let Some(b) = self.buffers.get_mut(old) {
            b.last_sels = Some(left);
        }
        // Restore the grid's current top before a history walk can request a different one.
        if let Some(attach) = attach {
            attach(self, view);
        }
        crate::view::ops::left_buffer(self, old);
        self.queue_event(
            EventKind::ViewBufferChanged,
            Some(buffer),
            vec![Value::Handle(crate::value::Handle::View(view))],
        );
        view
    }

    /// Preserve unsaved text before rolling back any open transaction.
    pub fn kill_buffer(&mut self, buffer: BufferId) {
        let Some(live) = self.buffers.get(buffer) else {
            return;
        };
        crate::session::restore::stop(live);
        crate::buffer::lifecycle::keep_unsaved(self, buffer);
        // While the buffer exists: the bus keeps its kind and modes for the event's subscribers.
        crate::event::buffer_killed(self, buffer);
        crate::edit::commit::rollback(self, buffer);
        // Prompts and previews can still show the buffer after window cleanup.
        crate::view::ops::buffer_killed(self, buffer);
        let gone: SmallVec<[ViewId; 2]> = self
            .views
            .iter()
            .filter(|(_, v)| v.buffer == buffer)
            .map(|(id, _)| id)
            .collect();
        for view in gone {
            self.views.remove(view);
            self.view_closed(view);
        }
        self.jumps.forget(buffer);
        self.pending_flush.retain(|b| *b != buffer);
        // Free large syntax trees on the reaper to avoid stalling the core.
        crate::syntax::sched::forget(self, buffer);
        if let Some(killed) = self.buffers.remove(buffer) {
            let managed = killed.ext.get::<NameBase>().map(|base| Arc::clone(&base.title));
            let (heavy, local) = killed.into_parts();
            defer_drop(heavy);
            drop(local);
            if let Some(base) = managed {
                uniquify(&mut self.buffers, &base);
            }
        }
    }

    /// Expands `\[command]` to its current keys. Use `message_literal` for user input.
    pub fn message(&mut self, text: impl Into<Arc<str>>) {
        let text = self.with_keys(text.into());
        self.message_literal(text);
    }

    pub fn message_literal(&mut self, text: impl Into<Arc<str>>) {
        let text = text.into();
        self.messages.push(Arc::clone(&text));
        self.echo(text);
    }

    pub(crate) fn message_in(&mut self, frame: FrameId, text: Arc<str>) {
        self.messages.push(Arc::clone(&text));
        crate::prompt::echo::post(self, frame, text, None);
    }

    fn with_keys(&self, text: Arc<str>) -> Arc<str> {
        if !text.contains("\\[") {
            return text;
        }
        let named = crate::keymap::describe::KeyNames::here(self)
            .substitute(&text)
            .into_owned();
        Arc::from(named)
    }

    fn error_message(&mut self, text: String) {
        let text = self.with_keys(Arc::from(text));
        self.messages.push_as(Arc::clone(&text), Severity::Error);
        self.echo(text);
    }

    fn echo(&mut self, text: Arc<str>) {
        if let Some(frame) = self.focused_frame() {
            crate::prompt::echo::post(self, frame, text, None);
        }
    }

    /// Shows progress without covering a prompt. A job can be waiting for the very answer
    /// its progress would hide, and repeated updates would keep resetting the message timeout.
    pub fn echo_progress(&mut self, text: Arc<str>) {
        if let Some(frame) = self.focused_frame().and_then(|f| self.frames.get_mut(f))
            && frame.echo.prompts.is_empty()
        {
            frame.echo.message = Some(text);
        }
    }

    pub fn clear_echo(&mut self) {
        for (_, frame) in self.frames.iter_mut() {
            frame.echo.message = None;
        }
    }

    /// Matches by pointer identity across frames.
    pub fn clear_echo_if(&mut self, echo: &Arc<str>) {
        for (_, frame) in self.frames.iter_mut() {
            frame.echo.clear_if(echo);
        }
    }

    /// Shows `new` in each frame that still shows this particular echo, without another line in Messages.
    pub(crate) fn replace_echo(&mut self, echo: &Arc<str>, new: &Arc<str>) {
        for (_, frame) in self.frames.iter_mut() {
            for shown in [&mut frame.echo.message, &mut frame.echo.held]
                .into_iter()
                .flatten()
            {
                if Arc::ptr_eq(shown, echo) {
                    *shown = Arc::clone(new);
                }
            }
        }
    }

    pub fn report_error(&mut self, what: &str, err: &CmdError) {
        crate::prompt::messages::record_error(self, what, err);
        match err {
            CmdError::Cancelled | CmdError::Reported(_) => {}
            CmdError::Internal(report) => {
                let door = self.contained.take();
                if !door
                    .as_ref()
                    .and_then(|d| d.backtrace.as_ref())
                    .zip(report.backtrace.as_ref())
                    .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
                {
                    self.show_internal(what, report);
                }
            }
            CmdError::User(message) => self.message(Arc::clone(message)),
            CmdError::UserLiteral(message) | CmdError::Stopped(message) => {
                self.message_literal(Arc::clone(message))
            }
            CmdError::Quit => self.message("Cancelled"),
            CmdError::ReadDenied { path, .. } => {
                let mut message = format!("{what}: {err}");
                crate::files::privileged::offer(self, path, &mut message);
                self.error_message(message);
            }
            CmdError::Failed { traceback, .. } => {
                self.error_message(format!("{what}: {err}"));
                if let Some(traceback) = traceback {
                    self.messages.push_continuation(Arc::clone(traceback));
                }
            }
            CmdError::Reentrant { .. } => self.error_message(format!("{what}: {err}")),
        }
    }

    pub(crate) fn report_contained(&mut self, what: &str, report: PanicReport) {
        self.show_internal(what, &report);
        self.contained = Some(report);
    }

    fn show_internal(&mut self, what: &str, report: &PanicReport) {
        self.error_message(format!("{what}: {}", CmdError::Internal(report.clone())));
        if let Some(backtrace) = &report.backtrace
            && backtrace.status() != std::backtrace::BacktraceStatus::Disabled
        {
            self.messages.push_continuation(backtrace.to_string());
        }
    }

    pub fn taint(&mut self) {
        self.tainted = true;
    }

    pub fn is_tainted(&self) -> bool {
        self.tainted
    }

    /// Opens a transaction on `b`. Returns false when the edit joins an open transaction.
    pub(crate) fn open_tx(&mut self, b: BufferId, spec: TxSpec) -> Result<bool, EditError> {
        crate::list::editable::check_open(self, b)?;
        self.open_session_tx(b, spec)
    }

    /// Only the edit session that locked a list may bypass its busy check.
    pub(crate) fn open_session_tx(&mut self, b: BufferId, spec: TxSpec) -> Result<bool, EditError> {
        self.may_change(b)?;
        let buffer = self.buffers.get(b).ok_or(EditError::NoBuffer)?;
        if buffer.open_tx().is_some() {
            return Ok(false);
        }
        let len = buffer.text().len();
        let view = spec
            .view
            .filter(|v| self.views.get(*v).is_some_and(|v| v.buffer == b))
            .or_else(|| self.view_showing(b));
        // A hidden buffer keeps the selections of the last view that left it.
        let sels_before = view
            .and_then(|v| self.views.get(v).map(|v| &v.sels))
            .or(buffer.last_sels.as_ref())
            .map_or_else(|| SelectionSet::new(0).snapshot(), SelectionSet::snapshot);
        let places = crate::edit::commit::places(self, b, view);
        let spec = TxSpec { view, ..spec };
        if let Some(buffer) = self.buffers.get_mut(b) {
            buffer.begin_tx(OpenTx::new(spec, len, sels_before, places));
        }
        self.open.push(b);
        Ok(true)
    }

    pub(crate) fn open_owned_by(&self, owned: impl Fn(TxOwner) -> bool) -> SmallVec<[BufferId; 2]> {
        self.open
            .iter()
            .copied()
            .filter(|b| {
                self.buffers
                    .get(*b)
                    .and_then(|buffer| buffer.open_tx())
                    .is_some_and(|tx| owned(tx.owner()))
            })
            .collect()
    }

    pub(crate) fn forget_open(&mut self, b: BufferId) {
        self.open.retain(|x| *x != b);
        self.pending_flush.retain(|x| *x != b);
    }

    pub(crate) fn note_pending(&mut self, b: BufferId) {
        if !self.pending_flush.contains(&b) {
            self.pending_flush.push(b);
        }
    }

    pub(crate) fn has_pending_flush(&self) -> bool {
        !self.pending_flush.is_empty()
    }

    pub(crate) fn flush_all(&mut self) {
        for b in self.pending_flush.clone() {
            self.flush(b);
        }
    }

    pub(crate) fn map_derived(&mut self, b: BufferId, cs: &ChangeSet) {
        self.map_derived_through(b, cs, cs);
    }

    /// Positions follow individual edits even when `cs` combines them.
    pub(crate) fn map_derived_through(&mut self, b: BufferId, cs: &ChangeSet, fine: &ChangeSet) {
        if let Some(buffer) = self.buffers.get_mut(b) {
            buffer.map_derived_through(cs, fine);
        }
        for (_, view) in self.views.iter_mut().filter(|(_, v)| v.buffer == b) {
            view.sels.map(fine, view.head_gravity);
        }
        self.diagnostics.follow(b, fine);
    }

    pub fn view_showing(&self, b: BufferId) -> Option<ViewId> {
        let selected = self
            .focused_frame()
            .and_then(|f| self.focused_view(f))
            .filter(|v| self.views.get(*v).is_some_and(|v| v.buffer == b));
        selected.or_else(|| self.views.iter().find(|(_, v)| v.buffer == b).map(|(id, _)| id))
    }

    /// Mark masked prompt changes secret before the buffer can disappear.
    pub(crate) fn queue_event(&mut self, kind: EventKind, buffer: Option<BufferId>, args: Vec<Value>) {
        let secret = kind == EventKind::BufferChanged
            && buffer
                .and_then(|b| self.buffers.get(b))
                .is_some_and(|b| b.flags.contains(BufferFlags::SECRET));
        self.events.events.push(QueuedEvent {
            kind,
            buffer,
            args,
            secret,
        });
    }

    pub(crate) fn take_events(&mut self) -> Vec<QueuedEvent> {
        for (id, old, new) in std::mem::take(&mut self.buffers.renamed) {
            if self.buffers.get(id).is_some() {
                crate::buffer::name::follow(self, id, &new);
                self.queue_event(
                    EventKind::BufferRenamed,
                    Some(id),
                    vec![Value::Map(std::rc::Rc::new(BTreeMap::from([
                        (Arc::from("previous"), Value::Str(old)),
                        (Arc::from("name"), Value::Str(new)),
                    ])))],
                );
            }
        }
        std::mem::take(&mut self.events.events)
    }

    pub(crate) fn has_events(&self) -> bool {
        !self.events.events.is_empty() || !self.buffers.renamed.is_empty()
    }

    pub(crate) fn has_pending_renames(&self) -> bool {
        !self.buffers.renamed.is_empty()
    }

    /// The events waiting for delivery, excluding renames still pending in `Buffers`.
    pub(crate) fn queued_events(&self) -> &[QueuedEvent] {
        &self.events.events
    }

    pub(crate) fn dirty_mut(&mut self) -> &mut Dirty {
        &mut self.dirty
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::session::restore::register_singleton(reg, MESSAGES_KIND);
    Ok(())
}

#[cfg(test)]
impl Editor {
    pub(crate) fn test_invocation(&mut self, command: ned_base::CommandId) -> crate::command::Invocation {
        let frame = self.focused_frame().unwrap();
        let view = self.focused_view(frame).unwrap();
        crate::command::Invocation {
            id: self.cmdloop.new_invocation(),
            command,
            frame,
            view,
            buffer: self.views[view].buffer,
            prompt: None,
            prefix: crate::command::Prefix::None,
            keys: ned_display::KeySeq::Keys(Default::default()),
            origin: crate::command::InvokeOrigin::Lua,
            last: None,
            shift_translated: false,
            cancel: ned_base::CancelToken::detached(),
            press: None,
            typed: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_inherit_the_window_directory_even_on_another_host() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let first = ed.focused_frame().unwrap();
            let view = ed.focused_view(first).unwrap();
            let remote = PathBuf::from("/ssh:host:/work/sub");
            let file = ed.create_buffer(BufferSpec::new("a", BufferKind::File).in_dir(remote.clone()));
            ed.show_buffer(view, file);
            let list = ed.create_singleton(BufferSpec::log("Jobs").tool("jobs"));
            ed.show_buffer(view, list);
            let help = ed.create_buffer(BufferSpec::log("Help"));
            assert_eq!(ed.buffers.get(help).unwrap().dir, remote);
            let local = ed.create_buffer(BufferSpec::scratch("local").in_dir("elsewhere".into()));
            let second = ed.create_frame(local, (640, 480), 1.0);
            assert!(crate::server::focus_frame(ed, second));
            let other = ed.focused_view(second).unwrap();
            ed.show_buffer(other, list);
            assert!(crate::server::focus_frame(ed, first));
            let inv = ed.test_invocation(ned_base::CommandId(0));
            assert_eq!(inv.directory(ed), Some(remote));
            assert_eq!(crate::view::buffer_dir(ed, other), Path::new("elsewhere"));

            ed.flush_all();
            let config = crate::view::WindowConfig::of_tab(ed, ed.frames[second].tab().unwrap());
            ed.show_buffer(other, file);
            assert!(crate::view::config::restore_current(ed, second, &config));
            let restored = ed.focused_view(second).unwrap();
            assert_eq!(crate::view::buffer_dir(ed, restored), Path::new("elsewhere"));
            let fixed = ed.create_singleton(BufferSpec::log("Output").tool("output").in_dir("fixed".into()));
            ed.show_buffer(view, fixed);
            assert_eq!(crate::view::buffer_dir(ed, view), Path::new("fixed"));
        });
    }

    #[test]
    fn session_names_stay_put_and_rename_is_atomic() {
        use crate::buffer::name::rename;
        let mut ed = Editor::new(RouteEpoch::new());
        let start = |ed: &mut Editor| {
            let name = ed.buffers.next_session_name("docs/claude");
            let id = ed.create_buffer(BufferSpec::scratch(&name));
            ed.buffers.remember_session_name(id, name);
            id
        };
        let first = start(&mut ed);
        let second = start(&mut ed);
        assert_eq!(&*rename(&mut ed, first, "  notes  ").unwrap(), "notes");
        assert!(rename(&mut ed, second, " notes").is_err());
        assert!(rename(&mut ed, second, "new\nline").is_err());
        assert_eq!(ed.buffers.by_name("docs/claude<2>"), Some(second));
        ed.kill_buffer(first);
        assert_eq!(ed.buffers.by_name("docs/claude<2>"), Some(second));
        let third = start(&mut ed);
        assert_eq!(ed.buffers.by_name("docs/claude<3>"), Some(third));
        rename(&mut ed, second, "review").unwrap();
        rename(&mut ed, third, "docs/claude<2>").unwrap();
        assert!(rename(&mut ed, second, "").is_err());
        assert_eq!(ed.buffers.by_name("review"), Some(second));
        rename(&mut ed, third, "").unwrap();
        assert_eq!(&*rename(&mut ed, second, "   ").unwrap(), "docs/claude<2>");
    }

    #[test]
    fn a_caught_update_does_not_hide_the_next_panic_with_the_same_message() {
        let t = crate::server::tests::TestCore::new();
        let panic = ned_base::trace::catch(|| {
            t.update(|_| panic!("separate failure"));
        })
        .unwrap_err();
        t.update(|cx| {
            let ed = cx.editor();
            let n = ed.messages.lines().count();
            let other = ned_base::trace::catch(|| panic!("separate failure")).unwrap_err();
            ed.report_error("other", &CmdError::Internal(other));
            assert!(ed.messages.lines().count() > n);
            ed.report_contained("first", panic.clone());
            let before = ed.messages.lines().count();
            ed.report_error("boundary", &CmdError::Internal(panic));
            assert_eq!(ed.messages.lines().count(), before);
        });
    }

    #[test]
    fn an_orphan_prompt_cannot_redirect_to_itself() {
        let mut ed = Editor::new(RouteEpoch::new());
        let a = ed.create_buffer(BufferSpec::scratch("prompt"));
        let b = ed.create_buffer(BufferSpec::scratch("other"));
        let v = ed.create_view(a, ViewRole::Prompt, 0);
        assert_eq!(crate::prompt::launch::origin_window(&ed, v), None);
        ed.show_buffer(v, b);
        assert_eq!(ed.views[v].buffer, a);
    }

    #[test]
    fn a_name_made_from_what_a_buffer_shows_comes_back_when_its_holder_goes() {
        let mut ed = Editor::new(RouteEpoch::new());
        let name = |ed: &Editor, b| ed.buffers.get(b).unwrap().name().to_string();
        let holder = ed.create_buffer(BufferSpec::scratch("~/"));
        let listing = ed.create_buffer(BufferSpec::scratch("~/"));
        ed.buffers.rename_derived(listing, "~/");
        assert_eq!(name(&ed, listing), "~/<2>");
        ed.kill_buffer(holder);
        assert_eq!(name(&ed, listing), "~/", "a kill");
        let moved = ed.create_buffer(BufferSpec::scratch("~/src/"));
        ed.buffers.rename_derived(moved, "~/");
        assert_eq!(name(&ed, moved), "~/<2>");
        ed.buffers.rename_derived(listing, "~/tmp/");
        assert_eq!(name(&ed, moved), "~/", "a listing moved to another directory");
        ed.buffers.rename_derived(listing, "~/");
        assert_eq!(name(&ed, listing), "~/<2>");
        ed.buffers.rename(moved, "notes");
        assert_eq!(name(&ed, listing), "~/", "a rename");
        let named = ed.create_buffer(BufferSpec::scratch("~/"));
        assert_eq!(name(&ed, named), "~/<2>");
        ed.buffers.rename(listing, "mine");
        assert_eq!(
            name(&ed, named),
            "~/<2>",
            "a name the user gave is made from nothing"
        );
    }
}
