// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Option resolution and updates. Validate the whole batch before writing any value.
//! Rollback restores both value and provenance, and must leave later writes intact.
//! Call [`invalidate`] when a change outside the store affects resolution.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, FrameId, ModeId, OptionId, UnitId, ViewId};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::OptionError;
use super::def::{Opt, OptFlags, OptValue, OptionDef, default_of, live};
use super::provenance::{Provenance, Source};
use super::scope::{OptScope, OptionCell};
use crate::buffer::Buffer;
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::event::kinds::EventKind;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::defer::{ScriptCall, Then};
use crate::value::{Callback, Handle, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use crate::view::view::View;

/// A counter the store shares with the read caches: bumped by every change a cell's epoch cannot show.
#[derive(Clone, Debug, Default)]
struct Generation(Rc<Cell<u64>>);

impl Generation {
    fn get(&self) -> u64 {
        self.0.get()
    }

    fn bump(&self) {
        self.0.set(self.0.get().wrapping_add(1));
    }

    fn same(&self, other: &Generation) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Debug, Default)]
struct ProjectValues {
    options: OptionCell,
    modes: HashMap<ModeId, OptionCell>,
}

#[derive(Debug, Default)]
pub struct OptionStore {
    global: OptionCell,
    modes: HashMap<ModeId, OptionCell>,
    projects: HashMap<PathBuf, ProjectValues>,
    generation: Generation,
    cache: ReadCache,
    /// Labels for option values, exposed by `ned.option.info`.
    labels: HashMap<OptionId, Labels>,
    examples: HashMap<OptionId, Value>,
    validators: HashMap<OptionId, Validator>,
}

type Labels = Vec<(Arc<str>, Arc<str>)>;
type Validator = fn(&Value) -> Result<(), OptionError>;

#[derive(Debug, Default)]
pub struct EditorConfigCell(OptionCell);

#[derive(Clone, Debug, Default)]
pub(crate) struct ReadCache(RefCell<CacheState>);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stamp {
    generation: u64,
    buffer: Option<BufferId>,
    buffer_epoch: u64,
    view_epoch: u64,
    major: Option<ModeId>,
    /// The project cache's generation: a root found or forgotten changes the project layers.
    projects: u64,
}

/// A key's name by the address and length of its `&'static str`: equal pointers are equal names.
type NameKey = (usize, usize);

#[derive(Clone, Debug, Default)]
struct CacheState {
    stamp: Stamp,
    generation: Option<Generation>,
    /// The resolved value of each key read; `None` when no option has the name.
    values: FxHashMap<NameKey, Option<Value>>,
}

impl ReadCache {
    fn read<R>(
        &self,
        stamp: impl FnOnce(u64) -> Stamp,
        name: NameKey,
        read: impl FnOnce(Option<&Value>) -> R,
    ) -> Option<R> {
        let state = self.0.borrow();
        let generation = state.generation.as_ref()?.get();
        if state.stamp != stamp(generation) {
            return None;
        }
        state.values.get(&name).map(|value| read(value.as_ref()))
    }

    fn fill(&self, stamp: Stamp, generation: &Generation, name: NameKey, value: Option<Value>) {
        let mut state = self.0.borrow_mut();
        let current = state.stamp == stamp && state.generation.as_ref().is_some_and(|g| g.same(generation));
        if !current {
            state.values.clear();
            state.stamp = stamp;
            state.generation = Some(generation.clone());
        }
        state.values.insert(name, value);
    }
}

/// Unknown options and values that fail conversion read as the key's default.
pub fn opt<T: OptValue>(ed: &Editor, key: Opt<T>, buffer: BufferId, view: ViewId) -> T {
    read_cached(ed, key, buffer, view, |value| {
        value.and_then(T::from_value).unwrap_or_else(key.default)
    })
}

/// Reads the stored representation without rebuilding a collection on each keypress.
pub(crate) fn read_cached<T: OptValue, R>(
    ed: &Editor,
    key: Opt<T>,
    buffer: BufferId,
    view: ViewId,
    read: impl Fn(Option<&Value>) -> R,
) -> R {
    let name = (key.name.as_ptr() as usize, key.name.len());
    let b = ed.buffers.get(buffer);
    let v = ed.views.get(view);
    // The cache shares the generation counter so a hit avoids the store's `TypeId` lookup.
    let store = || ed.ext.get::<OptionStore>();
    let cache = match (v, b) {
        (Some(v), _) => &v.opts.cache,
        (None, Some(b)) => &b.opts.cache,
        (None, None) => match store() {
            Some(store) => &store.cache,
            None => return read(resolve_name(ed, key.name, None, None).as_ref()),
        },
    };
    let stamp = |generation| Stamp {
        generation,
        buffer: b.map(|b| b.id),
        buffer_epoch: b.map_or(0, |b| b.opts.epoch()),
        view_epoch: v.map_or(0, |v| v.opts.epoch()),
        major: b.map(|b| b.major),
        projects: ed.projects.generation(),
    };
    if let Some(value) = cache.read(stamp, name, &read) {
        return value;
    }
    let resolved = resolve_name(ed, key.name, b, v);
    let value = read(resolved.as_ref());
    if let Some(store) = store() {
        cache.fill(stamp(store.generation.get()), &store.generation, name, resolved);
    }
    value
}

fn resolve_name(ed: &Editor, name: &str, buffer: Option<&Buffer>, view: Option<&View>) -> Option<Value> {
    let id = ed.reg.options.id(name)?;
    Some(lookup(ed, id, &Chain::reading(ed, buffer, view)).value)
}

pub fn frame_opt<T: OptValue>(ed: &Editor, key: Opt<T>, frame: FrameId) -> T {
    let read = |value: Option<&Value>| value.and_then(T::from_value).unwrap_or_else(key.default);
    let resolve = || {
        let id = ed.reg.options.id(key.name)?;
        Some(lookup(ed, id, &Chain::at(ed, &OptScope::Frame(frame))).value)
    };
    let (Some(cell), Some(store)) = (ed.frames.get(frame).map(|f| &f.opts), ed.ext.get::<OptionStore>())
    else {
        return read(resolve().as_ref());
    };
    let name = (key.name.as_ptr() as usize, key.name.len());
    // The chain of a frame has no buffer, view or project: the generation alone stamps it.
    let stamp = |generation| Stamp {
        generation,
        ..Stamp::default()
    };
    if let Some(value) = cell.cache.read(stamp, name, read) {
        return value;
    }
    let resolved = resolve();
    let value = read(resolved.as_ref());
    cell.cache
        .fill(stamp(store.generation.get()), &store.generation, name, resolved);
    value
}

pub fn value(ed: &Editor, id: OptionId, buffer: Option<BufferId>, view: Option<ViewId>) -> Value {
    origin(ed, id, buffer, view).0
}

/// Mode definitions and defaults have no provenance.
pub fn origin(
    ed: &Editor,
    id: OptionId,
    buffer: Option<BufferId>,
    view: Option<ViewId>,
) -> (Value, &'static str, Option<Provenance>) {
    let v = view.and_then(|v| ed.views.get(v));
    let b = buffer
        .or_else(|| v.map(|v| v.buffer))
        .and_then(|b| ed.buffers.get(b));
    let found = lookup(ed, id, &Chain::reading(ed, b, v));
    (found.value, found.layer, found.provenance)
}

/// At `.editorconfig` scope, the buffer's own value still takes precedence.
pub fn effective(ed: &Editor, id: OptionId, scope: &OptScope) -> Value {
    lookup(ed, id, &Chain::at(ed, scope)).value
}

/// Resolve what removing the buffer override would reveal, including project and mode settings.
pub fn inherited_by_buffer(ed: &Editor, id: OptionId, buffer: BufferId) -> Value {
    let mut chain = Chain::reading(ed, ed.buffers.get(buffer), None);
    chain.buffer = None;
    lookup(ed, id, &chain).value
}

pub fn held(ed: &Editor, id: OptionId, scope: &OptScope) -> Option<(Value, Provenance)> {
    cell(ed, scope).and_then(|c| c.get_with_provenance(id)).cloned()
}

/// A script can also write outside a load unit. Only a registered write belongs
/// to the unit, and a later session write can cover it.
pub fn held_by_unit(ed: &Editor, id: OptionId, scope: &OptScope) -> bool {
    last_write(ed, id, scope).is_some_and(|last| last.by_unit && holds(ed, scope, id, last.stored.as_ref()))
}

fn last_write<'a>(ed: &'a Editor, id: OptionId, scope: &OptScope) -> Option<&'a Undo> {
    ed.ext
        .get::<Writes>()
        .and_then(|writes| writes.0.get(&(scope.clone(), id))?.last())
}

pub fn set_example(ed: &mut Editor, id: OptionId, example: Value) {
    ed.ext
        .get_or_default::<OptionStore>()
        .examples
        .insert(id, example);
}

pub fn example(ed: &Editor, id: OptionId) -> Option<&Value> {
    ed.ext.get::<OptionStore>()?.examples.get(&id)
}

pub fn set_validator(ed: &mut Editor, id: OptionId, validate: Validator) {
    ed.ext
        .get_or_default::<OptionStore>()
        .validators
        .insert(id, validate);
}

pub(crate) fn validator(ed: &Editor, id: OptionId) -> Option<Validator> {
    ed.ext.get::<OptionStore>()?.validators.get(&id).copied()
}

pub fn set_labels(ed: &mut Editor, id: OptionId, labels: Labels) {
    ed.ext.get_or_default::<OptionStore>().labels.insert(id, labels);
}

pub fn labels(ed: &Editor, id: OptionId) -> &[(Arc<str>, Arc<str>)] {
    ed.ext
        .get::<OptionStore>()
        .and_then(|s| s.labels.get(&id))
        .map_or(&[], Vec::as_slice)
}

pub fn held_ids(ed: &Editor, scope: &OptScope) -> Vec<OptionId> {
    cell(ed, scope).map(|c| c.ids().collect()).unwrap_or_default()
}

/// The setter still needs to check that the scope's object exists.
pub fn from_text(
    ed: &Editor,
    name: &str,
    text: &str,
    scope: &OptScope,
) -> Result<(OptionId, Value), OptionError> {
    let def = ed
        .reg
        .options
        .id(name)
        .and_then(|id| live(ed, id))
        .ok_or_else(|| OptionError::Unknown(Arc::from(name)))?;
    if !scope.allowed(def.scopes) {
        return Err(OptionError::Scope(Arc::clone(&def.name)));
    }
    let value = def.ty.read_text(text).ok_or_else(|| {
        let expected = format!("expected {}, got {text:?}", def.ty.describe());
        invalid(def, &expected)
    })?;
    let value = def.normalize(value);
    def.ty.check(&value).map_err(|message| invalid(def, &message))?;
    Ok((def.id, value))
}

pub(crate) fn generation(ed: &Editor) -> u64 {
    ed.ext
        .get::<OptionStore>()
        .map_or(0, |store| store.generation.get())
}

/// Invalidates cached values when an input to the scope chain changes outside the store, such as
/// a buffer's project root or a mode's definition.
pub fn invalidate(ed: &Editor) {
    if let Some(store) = ed.ext.get::<OptionStore>() {
        store.generation.bump();
    }
}

/// Clear non-permanent values before major-mode setup without running appliers.
pub fn drop_buffer_locals(ed: &mut Editor, b: BufferId) {
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let permanent: Vec<OptionId> = buffer
        .opts
        .ids()
        .filter(|id| live(ed, *id).is_some_and(|d| d.flags.contains(OptFlags::PERMANENT)))
        .collect();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.opts.retain(|id| permanent.contains(&id));
    }
}

#[derive(Default)]
struct Chain<'a> {
    view: Option<&'a OptionCell>,
    buffer: Option<&'a OptionCell>,
    editorconfig: Option<&'a OptionCell>,
    project: Option<&'a ProjectValues>,
    modes: SmallVec<[ModeId; 4]>,
    frame: Option<&'a OptionCell>,
    store: Option<&'a OptionStore>,
}

struct Found {
    value: Value,
    layer: &'static str,
    provenance: Option<Provenance>,
}

impl<'a> Chain<'a> {
    fn reading(ed: &'a Editor, buffer: Option<&'a Buffer>, view: Option<&'a View>) -> Chain<'a> {
        let store = ed.ext.get::<OptionStore>();
        let project = buffer
            .and_then(|b| crate::project::root::lookup(ed, view.map_or(b.dir.as_path(), |v| v.directory(b))))
            .and_then(|root| store?.projects.get(&root.dir));
        Chain {
            view: view.map(|v| &v.opts),
            buffer: buffer.map(|b| &b.opts),
            editorconfig: buffer.and_then(|b| b.ext.get::<EditorConfigCell>()).map(|c| &c.0),
            project,
            modes: buffer.map(|b| mode_chain(ed, b.major)).unwrap_or_default(),
            frame: view
                .and_then(|v| ed.frame_showing(v.id))
                .and_then(|f| ed.frames.get(f))
                .map(|f| &f.opts),
            store,
        }
    }

    fn at(ed: &'a Editor, scope: &OptScope) -> Chain<'a> {
        let store = ed.ext.get::<OptionStore>();
        let project = |root: &PathBuf| store.and_then(|s| s.projects.get(root));
        match scope {
            OptScope::Global => Chain {
                store,
                ..Chain::default()
            },
            OptScope::Mode(m) => Chain {
                modes: mode_chain(ed, *m),
                store,
                ..Chain::default()
            },
            OptScope::Project(root) => Chain {
                project: project(root),
                store,
                ..Chain::default()
            },
            OptScope::ProjectMode(root, m) => Chain {
                project: project(root),
                modes: mode_chain(ed, *m),
                store,
                ..Chain::default()
            },
            OptScope::Buffer(b) | OptScope::EditorConfig(b) => Chain::reading(ed, ed.buffers.get(*b), None),
            OptScope::View(v) => {
                let view = ed.views.get(*v);
                Chain::reading(ed, view.and_then(|v| ed.buffers.get(v.buffer)), view)
            }
            OptScope::Frame(f) => Chain {
                frame: ed.frames.get(*f).map(|f| &f.opts),
                store,
                ..Chain::default()
            },
        }
    }
}

fn lookup(ed: &Editor, id: OptionId, chain: &Chain<'_>) -> Found {
    let from = |cell: Option<&OptionCell>, layer: &'static str| {
        let (value, provenance) = cell?.get_with_provenance(id)?;
        Some(Found {
            value: value.clone(),
            layer,
            provenance: Some(provenance.clone()),
        })
    };
    let project_modes = || {
        let project = chain.project?;
        chain
            .modes
            .iter()
            .find_map(|m| from(project.modes.get(m), "project_mode"))
    };
    let modes = || {
        chain.modes.iter().find_map(|m| {
            from(chain.store.and_then(|s| s.modes.get(m)), "mode").or_else(|| {
                Some(Found {
                    value: mode_value(ed, id, *m)?,
                    layer: "mode",
                    provenance: None,
                })
            })
        })
    };
    from(chain.view, "view")
        .or_else(|| from(chain.buffer, "buffer"))
        .or_else(|| from(chain.editorconfig, "editorconfig"))
        .or_else(project_modes)
        .or_else(modes)
        .or_else(|| from(chain.project.map(|p| &p.options), "project"))
        .or_else(|| from(chain.frame, "frame"))
        .or_else(|| from(chain.store.map(|s| &s.global), "global"))
        .unwrap_or_else(|| Found {
            value: live(ed, id).map_or(Value::Nil, default_of),
            layer: "default",
            provenance: None,
        })
}

fn mode_value(ed: &Editor, id: OptionId, m: ModeId) -> Option<Value> {
    let (_, value) = ed.reg.modes.get(m)?.options.iter().find(|(o, _)| *o == id)?;
    let def = live(ed, id)?;
    let value = def.normalize(value.clone());
    def.ty.check(&value).is_ok().then_some(value)
}

fn mode_chain(ed: &Editor, major: ModeId) -> SmallVec<[ModeId; 4]> {
    crate::mode::def::ancestry(&ed.reg.modes, major)
}

fn cell<'a>(ed: &'a Editor, scope: &OptScope) -> Option<&'a OptionCell> {
    let store = || ed.ext.get::<OptionStore>();
    match scope {
        OptScope::Global => store().map(|s| &s.global),
        OptScope::Mode(m) => store()?.modes.get(m),
        OptScope::Project(root) => store()?.projects.get(root).map(|p| &p.options),
        OptScope::ProjectMode(root, m) => store()?.projects.get(root)?.modes.get(m),
        OptScope::Buffer(b) => ed.buffers.get(*b).map(|b| &b.opts),
        OptScope::View(v) => ed.views.get(*v).map(|v| &v.opts),
        OptScope::EditorConfig(b) => ed.buffers.get(*b)?.ext.get::<EditorConfigCell>().map(|c| &c.0),
        OptScope::Frame(f) => ed.frames.get(*f).map(|f| &f.opts),
    }
}

/// Changes that no cell epoch shows must advance the store's generation.
fn write(
    ed: &mut Editor,
    scope: &OptScope,
    id: OptionId,
    entry: Option<(Value, Provenance)>,
) -> Option<(Value, Provenance)> {
    let put = |cell: &mut OptionCell| match entry {
        Some((value, provenance)) => cell.set(id, value, provenance),
        None => cell.unset(id),
    };
    let previous = match scope {
        OptScope::Buffer(b) => ed.buffers.get_mut(*b).and_then(|b| put(&mut b.opts)),
        OptScope::View(v) => ed.views.get_mut(*v).and_then(|v| put(&mut v.opts)),
        OptScope::Frame(f) => ed.frames.get_mut(*f).and_then(|f| put(&mut f.opts)),
        OptScope::EditorConfig(b) => ed
            .buffers
            .get_mut(*b)
            .and_then(|b| put(&mut b.ext.get_or_default::<EditorConfigCell>().0)),
        OptScope::Global => put(&mut ed.ext.get_or_default::<OptionStore>().global),
        OptScope::Mode(m) => put(ed
            .ext
            .get_or_default::<OptionStore>()
            .modes
            .entry(*m)
            .or_default()),
        OptScope::Project(root) => put(&mut ed
            .ext
            .get_or_default::<OptionStore>()
            .projects
            .entry(root.clone())
            .or_default()
            .options),
        OptScope::ProjectMode(root, m) => put(ed
            .ext
            .get_or_default::<OptionStore>()
            .projects
            .entry(root.clone())
            .or_default()
            .modes
            .entry(*m)
            .or_default()),
    };
    if !matches!(scope, OptScope::Buffer(_) | OptScope::View(_)) {
        invalidate(ed);
    }
    previous
}

#[derive(Clone, Debug)]
pub struct SetRequest {
    pub option: OptionId,
    pub scope: OptScope,
    /// The value; `None` removes the scope's value (`ned.option.reset`).
    pub value: Option<Value>,
    pub source: Source,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rollback {
    Each,
    Batch,
}

/// Lua appliers finish in the drain of the `update` that started the batch.
#[derive(Clone, Debug)]
pub struct Pending {
    result: Rc<RefCell<Option<Result<(), OptionError>>>>,
    name: Arc<str>,
}

impl Pending {
    fn new(name: Arc<str>) -> Self {
        Self {
            result: Rc::default(),
            name,
        }
    }

    /// Clones share one result. Taking it twice is an error.
    pub fn result(&self) -> Result<(), OptionError> {
        self.result.borrow_mut().take().unwrap_or_else(|| {
            Err(OptionError::Applier {
                name: Arc::clone(&self.name),
                message: Arc::from("the applier did not finish"),
            })
        })
    }

    fn put(&self, result: Result<(), OptionError>) {
        *self.result.borrow_mut() = Some(result);
    }
}

pub async fn set(core: &AsyncCx, o: OptionId, at: OptScope, v: Value) -> Result<(), OptionError> {
    let request = SetRequest {
        option: o,
        scope: at,
        value: Some(v),
        source: Source::Session,
    };
    match core.update(|cx| start(cx, vec![request], Rollback::Each)) {
        Ok(started) => started?.result(),
        Err(reentrant) => Err(OptionError::Applier {
            name: Arc::from(format!("#{}", o.0)),
            message: Arc::from(reentrant.to_string()),
        }),
    }
}

/// Validation errors return immediately. Applier failures restore the value and appear in `Messages`.
pub fn set_now(cx: &mut Cx<'_>, request: SetRequest) -> Result<(), OptionError> {
    begin(cx, vec![request], Rollback::Each, None, None)
}

/// As in [`set_now`], but withdraw the write when its load unit rolls back.
pub(crate) fn set_now_for_unit(
    cx: &mut Cx<'_>,
    request: SetRequest,
    unit: UnitId,
) -> Result<(), OptionError> {
    begin(cx, vec![request], Rollback::Each, None, Some(unit))
}

/// `Each` applies or restores each change before storing the next. `Batch` stores all changes first
/// and reruns successful appliers with their old values on failure.
pub fn start(cx: &mut Cx<'_>, requests: Vec<SetRequest>, rollback: Rollback) -> Result<Pending, OptionError> {
    start_in(cx, requests, rollback, None)
}

/// Undo an override with the original entry already in place when its applier
/// runs. A deferred failure can then identify the exact write it must undo.
pub fn reinstate(
    cx: &mut Cx<'_>,
    option: OptionId,
    scope: OptScope,
    entry: Option<(Value, Provenance)>,
) -> Result<Pending, OptionError> {
    let checked = check_entry(cx.editor(), option, scope, entry, None)?;
    Ok(start_checked(cx, checked, None))
}

/// Session assignments cover registered settings without joining their undo chain.
/// The chain still knows the live predecessor after repeated writes or a unit unload.
pub fn reset_session(cx: &mut Cx<'_>, option: OptionId, scope: OptScope) -> Result<Pending, OptionError> {
    let ed = cx.editor();
    let current = cell(ed, &scope).and_then(|c| c.get_with_provenance(option));
    let entry = last_write(ed, option, &scope)
        .and_then(|last| last.stored.as_ref())
        .filter(|stored| current.is_some_and(|value| value != *stored))
        .cloned();
    reinstate(cx, option, scope, entry)
}

/// Unit rollback runs the applier with the previous value. A failure leaves the unit's value in place.
pub fn start_for_unit(
    cx: &mut Cx<'_>,
    requests: Vec<SetRequest>,
    rollback: Rollback,
    unit: UnitId,
) -> Result<Pending, OptionError> {
    start_in(cx, requests, rollback, Some(unit))
}

fn start_in(
    cx: &mut Cx<'_>,
    requests: Vec<SetRequest>,
    rollback: Rollback,
    unit: Option<UnitId>,
) -> Result<Pending, OptionError> {
    let name = requests
        .first()
        .and_then(|r| live(cx.editor(), r.option))
        .map_or_else(|| Arc::from("option"), |d| Arc::clone(&d.name));
    let pending = Pending::new(name);
    begin(cx, requests, rollback, Some(pending.clone()), unit)?;
    Ok(pending)
}

#[derive(Clone, Debug)]
pub struct Registration {
    key: (OptScope, OptionId),
    id: Rc<()>,
}

impl Registration {
    fn bind(self, ed: &mut Editor, unit: UnitId) {
        ed.units.record(
            unit,
            Box::new(move |cx| {
                Undo::run(cx, self.key, &self.id, None);
            }),
        );
    }

    /// The menu has already applied a replacement or restored the old value.
    pub fn withdraw(self, ed: &mut Editor) {
        Undo::remove(ed, &self.key, &self.id);
    }

    /// Saving replaces every earlier write at this scope. Keep the saved value
    /// under later overrides, or leave the scope empty for the next scheme.
    pub fn commit(self, ed: &mut Editor, reset: bool) {
        let (scope, option) = &self.key;
        let Some(chain) = ed.ext.get_mut::<Writes>().and_then(|w| w.0.get_mut(&self.key)) else {
            return;
        };
        let Some(at) = chain.iter().position(|r| Rc::ptr_eq(&r.id, &self.id)) else {
            return;
        };
        drop(chain.drain(..at));
        chain[0].previous = None;
        if reset
            && let Some(stored) = Undo::remove(ed, &self.key, &self.id).and_then(|r| r.stored)
            && holds(ed, scope, *option, Some(&stored))
        {
            write(ed, scope, *option, None);
        }
    }

    /// Removes the write, even under a later write. Returns a result to check after the update
    /// if the option needs to be applied again.
    pub fn remove(&self, cx: &mut Cx<'_>) -> Option<Pending> {
        let name = live(cx.editor(), self.key.1).map_or_else(|| Arc::from("option"), |d| Arc::clone(&d.name));
        let pending = Pending::new(name);
        Undo::run(cx, self.key.clone(), &self.id, Some(pending.clone())).then_some(pending)
    }
}

/// A session assignment can outlive a switch. Remember the new scheme underneath it
/// without applying the value until reset. Registered settings have their own undo chain.
pub fn covered_scheme(ed: &mut Editor, unit: UnitId, option: OptionId, value: Value) -> Option<Registration> {
    if last_write(ed, option, &OptScope::Global).is_some() {
        return None;
    }
    let def = live(ed, option)?;
    let value = def.ty.normalize(value);
    if value == default_of(def) {
        return None;
    }
    let registration = Registration {
        key: (OptScope::Global, option),
        id: Rc::new(()),
    };
    let undo = Undo {
        by_unit: true,
        id: Rc::clone(&registration.id),
        stored: Some((value, Provenance::now(Source::Scheme))),
        previous: None,
    };
    ed.ext
        .get_or_default::<Writes>()
        .0
        .insert(registration.key.clone(), vec![undo]);
    registration.clone().bind(ed, unit);
    Some(registration)
}

/// Check [`Pending::result`] after the update for applier failures.
pub fn register(
    cx: &mut Cx<'_>,
    request: SetRequest,
    unit: Option<UnitId>,
) -> Result<(Pending, Registration), OptionError> {
    let id = Rc::new(());
    let checked = check(cx.editor(), request, Some(Rc::clone(&id)))?;
    let registration = Registration {
        key: (checked.scope.clone(), checked.option),
        id,
    };
    Ok((start_checked(cx, checked, unit), registration))
}

fn start_checked(cx: &mut Cx<'_>, checked: Checked, unit: Option<UnitId>) -> Pending {
    let pending = Pending::new(Arc::clone(&checked.name));
    apply_checked(
        cx,
        VecDeque::from([checked]),
        Rollback::Each,
        Some(pending.clone()),
        unit,
    );
    pending
}

struct Checked {
    registration: Option<Rc<()>>,
    option: OptionId,
    name: Arc<str>,
    scope: OptScope,
    entry: Option<(Value, Provenance)>,
    apply: Option<Callback>,
}

struct Change {
    option: OptionId,
    name: Arc<str>,
    scope: OptScope,
    /// Identifies a load unit's entry even if an applier writes the same option.
    registration: Option<Rc<()>>,
    previous: Option<(Value, Provenance)>,
    stored: Option<(Value, Provenance)>,
    /// `old` and `new` include fallbacks.
    old: Value,
    new: Value,
    applier: Option<Callback>,
    outcome: Outcome,
}

#[derive(Clone, Debug)]
enum Outcome {
    Waiting,
    Stands,
    Failed(ScriptError),
}

struct Batch {
    queue: VecDeque<Checked>,
    changes: Vec<Change>,
    rollback: Rollback,
    waiting: usize,
    reply: Option<Pending>,
    unit: Option<UnitId>,
}

/// The change an inline applier is handling. A nested set borrows this slot for its own call.
#[derive(Default)]
struct Applying(Option<(Rc<RefCell<Batch>>, usize)>);

/// The entry before a Rust applier's change, including its source. An explicit default and an
/// unset option have the same effective value but need different rollbacks.
pub fn previous(ed: &Editor, option: OptionId, scope: &OptScope) -> Option<(Value, Provenance)> {
    let (batch, index) = ed.ext.get::<Applying>()?.0.as_ref()?;
    let batch = batch.borrow();
    let change = batch.changes.get(*index)?;
    if change.option != option || &change.scope != scope {
        return None;
    }
    change.previous.clone()
}

fn fire_applier(
    cx: &mut Cx<'_>,
    batch: &Rc<RefCell<Batch>>,
    index: usize,
    applier: &Callback,
    args: Vec<Value>,
    then: Then,
) {
    if matches!(applier, Callback::Script(_)) {
        cx.fire(applier, args, Some(then));
        return;
    }
    let outer = cx
        .editor()
        .ext
        .get_or_default::<Applying>()
        .0
        .replace((Rc::clone(batch), index));
    cx.fire(applier, args, Some(then));
    cx.editor().ext.get_or_default::<Applying>().0 = outer;
}

fn begin(
    cx: &mut Cx<'_>,
    requests: Vec<SetRequest>,
    rollback: Rollback,
    reply: Option<Pending>,
    unit: Option<UnitId>,
) -> Result<(), OptionError> {
    let queue = requests
        .into_iter()
        .map(|r| check(cx.editor(), r, unit.map(|_| Rc::new(()))))
        .collect::<Result<VecDeque<_>, _>>()?;
    apply_checked(cx, queue, rollback, reply, unit);
    Ok(())
}

fn apply_checked(
    cx: &mut Cx<'_>,
    queue: VecDeque<Checked>,
    rollback: Rollback,
    reply: Option<Pending>,
    unit: Option<UnitId>,
) -> Rc<RefCell<Batch>> {
    let batch = Rc::new(RefCell::new(Batch {
        queue,
        changes: Vec::new(),
        rollback,
        waiting: 0,
        reply,
        unit,
    }));
    match rollback {
        Rollback::Each => apply_each(cx, &batch),
        Rollback::Batch => apply_all(cx, &batch),
    }
    batch
}

fn apply_all(cx: &mut Cx<'_>, batch: &Rc<RefCell<Batch>>) {
    let calls: Vec<(usize, Callback, Vec<Value>)> = {
        let mut b = batch.borrow_mut();
        let ed = cx.editor();
        let queue = std::mem::take(&mut b.queue);
        b.changes = queue.into_iter().map(|c| store(ed, c, b.unit)).collect();
        let calls: Vec<_> = b
            .changes
            .iter()
            .enumerate()
            .filter_map(|(i, c)| Some((i, c.applier.clone()?, applier_args(ed, &c.new, &c.old, &c.scope))))
            .collect();
        b.waiting = calls.len();
        calls
    };
    if calls.is_empty() {
        finish(cx, batch);
    }
    for (index, applier, args) in calls {
        let pending = Rc::clone(batch);
        let then = move |cx: &mut Cx<'_>, result| {
            let done = {
                let mut b = pending.borrow_mut();
                answer(cx.editor(), &mut b, index, result);
                b.waiting = b.waiting.saturating_sub(1);
                b.waiting == 0
            };
            if done {
                finish(cx, &pending);
            }
        };
        fire_applier(cx, batch, index, &applier, args, Box::new(then));
    }
}

/// Defer the rest of the batch at the first Lua applier to avoid nesting a drain per option.
fn apply_each(cx: &mut Cx<'_>, batch: &Rc<RefCell<Batch>>) {
    let Some(due) = advance(cx, batch) else {
        return;
    };
    let origin = due.script.origin();
    let run = SetRun {
        batch: Rc::clone(batch),
        due: RefCell::new(Some(due)),
        origin,
    };
    let abandoned = Rc::clone(batch);
    cx.defer(ScriptCall {
        cb: Rc::new(run),
        args: Vec::new(),
        then: Some(Box::new(move |cx, result| {
            if let Err(err) = result {
                abandon(cx, &abandoned, err);
            }
        })),
    });
}

struct Due {
    index: usize,
    script: Rc<dyn ScriptFn>,
    args: Vec<Value>,
}

fn advance(cx: &mut Cx<'_>, batch: &Rc<RefCell<Batch>>) -> Option<Due> {
    loop {
        let next = batch.borrow_mut().queue.pop_front();
        let Some(checked) = next else {
            finish(cx, batch);
            return None;
        };
        let change = store(cx.editor(), checked, batch.borrow().unit);
        let call = change.applier.clone().map(|applier| {
            let args = applier_args(cx.editor(), &change.new, &change.old, &change.scope);
            (applier, args)
        });
        let index = {
            let mut b = batch.borrow_mut();
            b.changes.push(change);
            b.changes.len() - 1
        };
        match call {
            Some((Callback::Script(script), args)) => return Some(Due { index, script, args }),
            Some((applier, args)) => {
                let pending = Rc::clone(batch);
                let then = move |cx: &mut Cx<'_>, result| {
                    answer(cx.editor(), &mut pending.borrow_mut(), index, result);
                };
                fire_applier(cx, batch, index, &applier, args, Box::new(then));
            }
            None => {}
        }
    }
}

fn answer(ed: &mut Editor, batch: &mut Batch, index: usize, result: Result<Value, ScriptError>) {
    let each = batch.rollback == Rollback::Each;
    if let Some(change) = batch.changes.get_mut(index) {
        change.outcome = match result {
            Ok(_) => Outcome::Stands,
            Err(err) => {
                if each {
                    restore(ed, change);
                }
                Outcome::Failed(err)
            }
        };
    }
}

/// Interrupting an applier rolls its option back and stops the batch.
struct SetRun {
    batch: Rc<RefCell<Batch>>,
    due: RefCell<Option<Due>>,
    origin: SourceLoc,
}

impl ScriptFn for SetRun {
    fn call(&self, core: &AsyncCx, _args: Vec<Value>) -> Result<Value, ScriptError> {
        loop {
            let due = self.due.borrow_mut().take();
            let Some(Due { index, script, args }) = due else {
                return Ok(Value::Nil);
            };
            let result = script.call(core, args);
            let interrupted = matches!(result, Err(ScriptError::Interrupted(_)));
            let next = core
                .update(|cx| {
                    answer(cx.editor(), &mut self.batch.borrow_mut(), index, result);
                    if interrupted {
                        self.batch.borrow_mut().queue.clear();
                    }
                    advance(cx, &self.batch)
                })
                .map_err(|err| ScriptError::Reentrant {
                    origin: SourceLoc::of(err.at),
                })?;
            *self.due.borrow_mut() = next;
        }
    }

    fn start(&self, _core: &AsyncCx, _args: Vec<Value>, _cancel: CancelToken) -> ScriptTask {
        let origin = self.origin.clone();
        Box::pin(async move { Err(ScriptError::AsyncOutsideTask { origin }) })
    }

    fn origin(&self) -> SourceLoc {
        self.origin.clone()
    }
}

fn abandon(cx: &mut Cx<'_>, batch: &Rc<RefCell<Batch>>, err: ScriptError) {
    let waited = {
        let mut b = batch.borrow_mut();
        b.queue.clear();
        let ed = cx.editor();
        let mut waited = false;
        for change in b.changes.iter_mut() {
            if matches!(change.outcome, Outcome::Waiting) {
                restore(ed, change);
                change.outcome = Outcome::Failed(err.clone());
                waited = true;
            }
        }
        waited
    };
    // Without a waiting applier, calling `finish` again would announce changes twice.
    if waited {
        finish(cx, batch);
    }
}

/// Check a proposed change without writing it or running its applier.
pub fn validate(ed: &Editor, request: SetRequest) -> Result<(), OptionError> {
    check(ed, request, None).map(drop)
}

fn check(ed: &Editor, r: SetRequest, registration: Option<Rc<()>>) -> Result<Checked, OptionError> {
    let entry = r.value.map(|v| (v, Provenance::now(r.source)));
    check_entry(ed, r.option, r.scope, entry, registration)
}

fn check_entry(
    ed: &Editor,
    option: OptionId,
    scope: OptScope,
    entry: Option<(Value, Provenance)>,
    registration: Option<Rc<()>>,
) -> Result<Checked, OptionError> {
    let def = live(ed, option).ok_or_else(|| OptionError::Unknown(Arc::from(format!("#{}", option.0))))?;
    if !scope.allowed(def.scopes) {
        return Err(OptionError::Scope(Arc::clone(&def.name)));
    }
    if let Some(gone) = missing_target(ed, &scope) {
        return Err(invalid(def, gone));
    }
    let entry = entry.map(|(v, p)| (def.normalize(v), p));
    if let Some((v, _)) = &entry {
        def.ty.check(v).map_err(|message| invalid(def, &message))?;
        if let Some(validate) = validator(ed, option) {
            validate(v)?;
        }
    }
    Ok(Checked {
        registration,
        option,
        name: Arc::clone(&def.name),
        scope,
        entry,
        apply: def.apply.clone(),
    })
}

fn invalid(def: &OptionDef, message: &str) -> OptionError {
    OptionError::Invalid {
        name: Arc::clone(&def.name),
        message: Arc::from(message),
    }
}

fn missing_target(ed: &Editor, scope: &OptScope) -> Option<&'static str> {
    match scope {
        OptScope::Buffer(b) | OptScope::EditorConfig(b) => {
            ed.buffers.get(*b).is_none().then_some("the buffer is gone")
        }
        OptScope::View(v) => ed.views.get(*v).is_none().then_some("the view is gone"),
        OptScope::Frame(f) => ed.frames.get(*f).is_none().then_some("the frame is gone"),
        OptScope::Mode(m) | OptScope::ProjectMode(_, m) => {
            ed.reg.modes.get(*m).is_none().then_some("no such mode")
        }
        OptScope::Global | OptScope::Project(_) => None,
    }
}

fn store(ed: &mut Editor, c: Checked, unit: Option<UnitId>) -> Change {
    let old = effective(ed, c.option, &c.scope);
    let previous = write(ed, &c.scope, c.option, c.entry.clone());
    let new = effective(ed, c.option, &c.scope);
    let applier = c.apply.filter(|_| old != new);
    // Appliers see all the stored values of an atomic batch. Their own writes
    // must follow these in the undo chain, even when they finish first.
    if let Some(id) = &c.registration {
        ed.ext
            .get_or_default::<Writes>()
            .0
            .entry((c.scope.clone(), c.option))
            .or_default()
            .push(Undo {
                by_unit: unit.is_some(),
                id: Rc::clone(id),
                stored: c.entry.clone(),
                previous: previous.clone(),
            });
    }
    Change {
        registration: c.registration,
        option: c.option,
        name: c.name,
        scope: c.scope,
        previous,
        stored: c.entry,
        outcome: if applier.is_some() {
            Outcome::Waiting
        } else {
            Outcome::Stands
        },
        applier,
        old,
        new,
    }
}

fn applier_args(ed: &Editor, new: &Value, old: &Value, scope: &OptScope) -> Vec<Value> {
    vec![new.clone(), old.clone(), scope_value(ed, scope)]
}

pub fn scope_value(ed: &Editor, scope: &OptScope) -> Value {
    let mut fields: BTreeMap<Arc<str>, Value> = BTreeMap::new();
    fields.insert(Arc::from("scope"), Value::from(scope.kind()));
    let mode = |m: &ModeId| {
        ed.reg
            .modes
            .get(*m)
            .map_or(Value::Nil, |d| Value::Str(Arc::clone(&d.name)))
    };
    let path = |root: &PathBuf| Value::from(root.to_string_lossy().as_ref());
    match scope {
        OptScope::Global => {}
        OptScope::Mode(m) => {
            fields.insert(Arc::from("mode"), mode(m));
        }
        OptScope::Project(root) => {
            fields.insert(Arc::from("project"), path(root));
        }
        OptScope::ProjectMode(root, m) => {
            fields.insert(Arc::from("project"), path(root));
            fields.insert(Arc::from("mode"), mode(m));
        }
        OptScope::Buffer(b) | OptScope::EditorConfig(b) => {
            fields.insert(Arc::from("buffer"), Value::Handle(Handle::Buffer(*b)));
        }
        OptScope::View(v) => {
            fields.insert(Arc::from("view"), Value::Handle(Handle::View(*v)));
        }
        OptScope::Frame(f) => {
            fields.insert(Arc::from("frame"), Value::Handle(Handle::Frame(*f)));
        }
    }
    Value::Map(Rc::new(fields))
}

fn finish(cx: &mut Cx<'_>, batch: &Rc<RefCell<Batch>>) {
    let mut b = batch.borrow_mut();
    let failure = b.changes.iter().find_map(|c| match &c.outcome {
        Outcome::Failed(err) => Some((Arc::clone(&c.name), err.clone())),
        _ => None,
    });
    let mut undo: Vec<(Callback, Vec<Value>)> = Vec::new();
    if failure.is_some() && b.rollback == Rollback::Batch {
        for change in b.changes.iter_mut().rev() {
            if restore(cx.editor(), change)
                && let (Outcome::Stands, Some(applier)) = (&change.outcome, &change.applier)
            {
                let args = applier_args(cx.editor(), &change.old, &change.new, &change.scope);
                undo.push((applier.clone(), args));
            }
            change.outcome = Outcome::Failed(ScriptError::Cancelled);
        }
    }
    let mut changed = false;
    for change in b.changes.iter().filter(|c| matches!(c.outcome, Outcome::Stands)) {
        if change.old == change.new {
            continue;
        }
        changed = true;
        let args = vec![
            scope_value(cx.editor(), &change.scope),
            change.old.clone(),
            change.new.clone(),
        ];
        cx.emit(
            EventKind::OptionChanged(change.option),
            scope_buffer(&change.scope),
            args,
        );
    }
    if changed {
        cx.editor().dirty_mut().all = true;
    }
    if let Some(unit) = b.unit {
        let stands = b.changes.iter().filter(|c| matches!(c.outcome, Outcome::Stands));
        for change in stands {
            if let Some(id) = change.registration.clone() {
                let key = (change.scope.clone(), change.option);
                Registration { key, id }.bind(cx.editor(), unit);
            }
        }
    }
    let reply = b.reply.take();
    drop(b);
    match (reply, failure) {
        (Some(pending), None) => pending.put(Ok(())),
        (Some(pending), Some((name, err))) => pending.put(Err(applier_error(&name, &err))),
        (None, Some((name, err))) => report(cx.editor(), &name, &err),
        (None, None) => {}
    }
    for (applier, args) in undo {
        cx.fire(&applier, args, None);
    }
}

fn scope_buffer(scope: &OptScope) -> Option<BufferId> {
    match scope {
        OptScope::Buffer(b) | OptScope::EditorConfig(b) => Some(*b),
        _ => None,
    }
}

fn restore(ed: &mut Editor, change: &Change) -> bool {
    let previous = if let Some(id) = &change.registration {
        let key = (change.scope.clone(), change.option);
        let Some(record) = Undo::remove(ed, &key, id) else {
            return false;
        };
        record.previous
    } else {
        change.previous.clone()
    };
    if holds(ed, &change.scope, change.option, change.stored.as_ref()) {
        write(ed, &change.scope, change.option, previous);
        true
    } else {
        false
    }
}

fn holds(ed: &Editor, scope: &OptScope, id: OptionId, entry: Option<&(Value, Provenance)>) -> bool {
    cell(ed, scope).and_then(|c| c.get_with_provenance(id)) == entry
}

#[derive(Default)]
struct Writes(HashMap<(OptScope, OptionId), Vec<Undo>>);

struct Undo {
    /// Only a load unit can be withdrawn by a configuration reload.
    by_unit: bool,
    id: Rc<()>,
    stored: Option<(Value, Provenance)>,
    previous: Option<(Value, Provenance)>,
}

impl Undo {
    /// Remove a failed or unloaded write. A later writer inherits its predecessor.
    fn remove(ed: &mut Editor, key: &(OptScope, OptionId), id: &Rc<()>) -> Option<Self> {
        let writes = &mut ed.ext.get_or_default::<Writes>().0;
        let chain = writes.get_mut(key)?;
        let at = chain.iter().rposition(|change| Rc::ptr_eq(&change.id, id))?;
        let record = chain.remove(at);
        if let Some(next) = chain.get_mut(at) {
            if next.previous == record.stored {
                next.previous = record.previous;
            }
            return None;
        }
        if chain.is_empty() {
            writes.remove(key);
        }
        Some(record)
    }

    fn run(cx: &mut Cx<'_>, key: (OptScope, OptionId), id: &Rc<()>, reply: Option<Pending>) -> bool {
        let ed = cx.editor();
        let Some(record) = Self::remove(ed, &key, id) else {
            return false;
        };
        let (scope, option) = key;
        let apply = live(ed, option).and_then(|def| def.apply.clone());
        write_back(
            cx,
            option,
            scope,
            record.stored.as_ref(),
            record.previous,
            apply,
            reply,
        )
    }
}

/// A late failure must leave later writes intact, even if only the provenance changed.
/// Announces a change without calling the applier again. Returns whether the effective value changed.
pub fn restore_if_held(
    cx: &mut Cx<'_>,
    option: OptionId,
    scope: OptScope,
    stored: Option<&(Value, Provenance)>,
    previous: Option<(Value, Provenance)>,
) -> bool {
    let Some(def) = live(cx.editor(), option) else {
        return false;
    };
    if !scope.allowed(def.scopes)
        || previous
            .as_ref()
            .is_some_and(|(value, _)| def.ty.check(value).is_err())
    {
        return false;
    }
    write_back(cx, option, scope, stored, previous, None, None)
}

fn write_back(
    cx: &mut Cx<'_>,
    option: OptionId,
    scope: OptScope,
    stored: Option<&(Value, Provenance)>,
    entry: Option<(Value, Provenance)>,
    apply: Option<Callback>,
    reply: Option<Pending>,
) -> bool {
    let ed = cx.editor();
    if missing_target(ed, &scope).is_some() || !holds(ed, &scope, option, stored) {
        return false;
    }
    let Some(def) = live(ed, option) else {
        return false;
    };
    let restore = Checked {
        registration: None,
        option,
        name: Arc::clone(&def.name),
        scope,
        entry,
        apply,
    };
    let batch = apply_checked(cx, VecDeque::from([restore]), Rollback::Each, reply, None);
    batch
        .borrow()
        .changes
        .iter()
        .any(|change| change.old != change.new)
}

fn applier_error(name: &Arc<str>, err: &ScriptError) -> OptionError {
    OptionError::Applier {
        name: Arc::clone(name),
        message: Arc::from(err.to_string()),
    }
}

fn report(ed: &mut Editor, name: &str, err: &ScriptError) {
    ed.message(format!("[ned][error] {name}: {err}"));
    if let ScriptError::Raised {
        traceback: Some(traceback),
        ..
    } = err
    {
        ed.messages.push_continuation(Arc::clone(traceback));
    }
}

/// Create the store now so the first read can cache its result.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.editor().ext.get_or_default::<OptionStore>();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_deeply_derived_mode_inherits_its_root_options() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let root = ed.reg.modes.id("plain").unwrap();
            let option = ed.reg.options.id("keys.echo_keystrokes_ms").unwrap();
            let mut parent = root;
            for i in 0..18 {
                let mut mode = ed.reg.modes.get(root).unwrap().clone();
                mode.name = Arc::from(format!("derived-{i}"));
                mode.parent = Some(parent);
                mode.id = ed.reg.modes.next_id().unwrap();
                parent = ed.reg.modes.insert(mode.name.clone(), mode).unwrap();
            }
            ed.reg
                .modes
                .get_mut(root)
                .unwrap()
                .options
                .push((option, Value::Int(231)));
            assert_eq!(effective(ed, option, &OptScope::Mode(parent)), Value::Int(231));
        });
    }

    #[test]
    fn saving_a_reset_preserves_an_independent_session_write_of_the_same_value() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let option = cx.editor().reg.options.id("keys.echo_keystrokes_ms").unwrap();
            let value = default_of(live(cx.editor(), option).unwrap());
            let request = SetRequest {
                option,
                scope: OptScope::Global,
                value: Some(value.clone()),
                source: Source::Session,
            };
            let (pending, reset) = register(cx, request, None).unwrap();
            pending.result().unwrap();
            assert!(!held_by_unit(cx.editor(), option, &OptScope::Global));
            let later = (
                value,
                Provenance {
                    source: Source::Session,
                    at: std::time::UNIX_EPOCH,
                },
            );
            reinstate(cx, option, OptScope::Global, Some(later.clone()))
                .unwrap()
                .result()
                .unwrap();
            reset.commit(cx.editor(), true);
            assert_eq!(held(cx.editor(), option, &OptScope::Global), Some(later));
        });
    }

    #[test]
    fn rolling_back_a_batch_does_not_undo_an_applier_after_another_write() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let option = cx.editor().reg.options.id("keys.echo_keystrokes_ms").unwrap();
            let request = |n| SetRequest {
                option,
                scope: OptScope::Global,
                value: Some(Value::Int(n)),
                source: Source::Session,
            };
            let entry = check(cx.editor(), request(1), None).unwrap();
            let mut applied = store(cx.editor(), entry, None);
            applied.outcome = Outcome::Stands;
            let called = Rc::new(std::cell::Cell::new(false));
            let ran = Rc::clone(&called);
            applied.applier = Some(Callback::Rust(Rc::new(move |_: &mut Cx<'_>, _: &[Value]| {
                ran.set(true);
                Ok(Value::Nil)
            })));
            let entry = check(cx.editor(), request(2), None).unwrap();
            let mut failed = store(cx.editor(), entry, None);
            failed.outcome = Outcome::Failed(ScriptError::Cancelled);
            set_now(cx, request(3)).unwrap();
            let batch = Batch {
                queue: VecDeque::new(),
                changes: vec![applied, failed],
                rollback: Rollback::Batch,
                waiting: 0,
                reply: None,
                unit: None,
            };
            finish(cx, &Rc::new(RefCell::new(batch)));
            assert!(!called.get());
            assert_eq!(effective(cx.editor(), option, &OptScope::Global), Value::Int(3));
        });
    }

    #[test]
    fn unloading_an_atomic_batch_also_undoes_its_appliers_write() {
        use crate::option::ScopeMask;
        use crate::registry::OwnerClass;

        for fail in [false, true] {
            let t = crate::server::tests::TestCore::new();
            t.update(|cx| {
                let option = cx.editor().reg.options.id("keys.echo_keystrokes_ms").unwrap();
                let original = held(cx.editor(), option, &OptScope::Global);
                let unit = cx.editor().units.open("config");
                let request = move |n| SetRequest {
                    option,
                    scope: OptScope::Global,
                    value: Some(Value::Int(n)),
                    source: Source::Session,
                };
                let mut flag = Opt {
                    name: "test.flag",
                    default: || false,
                }
                .definition("Change the delay.", ScopeMask::GLOBAL);
                flag.apply = Some(Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, args: &[Value]| {
                    if args[0] == Value::Bool(true) {
                        start_for_unit(cx, vec![request(2)], Rollback::Each, unit)
                            .unwrap()
                            .result()
                            .unwrap();
                        if fail {
                            return Err(crate::CmdError::user("applier failed"));
                        }
                    }
                    Ok(Value::Nil)
                })));
                let flag = Registrar::new(cx.editor(), unit, OwnerClass::User)
                    .option(flag)
                    .unwrap();
                let enable = SetRequest {
                    option: flag,
                    scope: OptScope::Global,
                    value: Some(Value::Bool(true)),
                    source: Source::Session,
                };
                let batch = start_for_unit(cx, vec![enable, request(1)], Rollback::Batch, unit).unwrap();
                assert_eq!(batch.result().is_err(), fail);
                assert_eq!(effective(cx.editor(), option, &OptScope::Global), Value::Int(2));
                crate::unit::rollback(cx, unit);
                assert_eq!(held(cx.editor(), option, &OptScope::Global), original);
            });
        }
    }

    #[test]
    fn unloading_out_of_order_skips_closed_option_writers() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let option = cx.editor().reg.options.id("keys.echo_keystrokes_ms").unwrap();
            let original = effective(cx.editor(), option, &OptScope::Global);
            let mut set = |name: &str, n| {
                let unit = cx.editor().units.open(name);
                let request = SetRequest {
                    option,
                    scope: OptScope::Global,
                    value: Some(Value::Int(n)),
                    source: Source::Session,
                };
                start_for_unit(cx, vec![request], Rollback::Each, unit).unwrap();
                unit
            };
            let a = set("first", 1);
            let b = set("second", 2);
            crate::unit::rollback(cx, a);
            assert_eq!(effective(cx.editor(), option, &OptScope::Global), Value::Int(2));
            crate::unit::rollback(cx, b);
            assert_eq!(effective(cx.editor(), option, &OptScope::Global), original);
        });
    }
}
