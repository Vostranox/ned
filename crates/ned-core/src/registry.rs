// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Registration and rollback. Units can unload in any order. Undo only registrations
//! the unit still owns and restore only definitions whose owners are still loaded.

use std::any::Any;
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{
    CommandId, ErrorKind, FaceId, KeymapId, Kinded, ModeId, NamespaceId, OptionId, StateId, SubId, UnitId,
};
use ned_display::KeyParseError;

use crate::api_registry::ApiMethodErased;
use crate::buffer::external::ExternalApplyHook;
use crate::buffer::kind::BufferKindDef;
use crate::command::args::ArgResolver;
use crate::command::def::{CmdFlags, CommandDef, Handler};
use crate::command::dispatch::{
    DispatchHooks, InvocationObserver, LossageSink, MacroSink, PendingKeysHook, PointerSink,
    PostInvocationHook, PreeditSink, PrefixSource,
};
use crate::cx::Cx;
use crate::decor::viewport::{InstalledDecorator, ViewportDecorator};
use crate::editor::Editor;
use crate::event::bus::{Subscription, Subscriptions};
use crate::face::spec::FaceSpec;
use crate::files::visit::DirVisitor;
use crate::keymap::layer::LayerDef;
use crate::keymap::map::{Binding, Keymap};
use crate::modal::state::StateDef;
use crate::mode::def::ModeDef;
use crate::option::def::OptionDef;
use crate::prompt::completer::PromptCompleter;
use crate::proposal::ProposalSink;
use crate::term::{TermRouter, TermStarter};
use crate::value::ScriptHost;

/// A keymap slot keeps one binding per class. The highest applicable class wins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OwnerClass {
    #[default]
    Base,
    Scheme,
    Package,
    User,
}

impl OwnerClass {
    pub const fn name(self) -> &'static str {
        match self {
            OwnerClass::Base => "base",
            OwnerClass::Scheme => "scheme",
            OwnerClass::Package => "package",
            OwnerClass::User => "user",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RegisterError {
    #[error("{what} `{name}` is already defined")]
    Duplicate { what: &'static str, name: Arc<str> },
    #[error("{what} `{name}`: the name is taken by {owner}")]
    Taken {
        what: &'static str,
        name: Arc<str>,
        owner: Arc<str>,
    },
    #[error("unknown {what} `{name}`")]
    Unknown { what: &'static str, name: Arc<str> },
    #[error("bad key description: {0}")]
    Keys(#[from] KeyParseError),
    #[error("{0}")]
    Invalid(Arc<str>),
}

impl Kinded for RegisterError {
    fn kind(&self) -> ErrorKind {
        match self {
            RegisterError::Duplicate { .. } | RegisterError::Taken { .. } => ErrorKind::Conflict,
            RegisterError::Unknown { .. } => ErrorKind::NotFound,
            RegisterError::Keys(_) | RegisterError::Invalid(_) => ErrorKind::InvalidArgument,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{feature}: {message}")]
pub struct StartError {
    pub feature: &'static str,
    pub message: String,
}

impl Kinded for StartError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Internal
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BackgroundStep {
    pub purpose: &'static str,
    pub step: fn(&mut Cx<'_>),
    pub owner: UnitId,
    order: u64,
}

/// `ned-lua` downcasts the module so `ned-core` need not depend on `mlua`.
pub trait LuaModuleErased: Any {
    /// The namespace under `ned.` (`"terminal"` for `ned.terminal`).
    fn name(&self) -> &'static str;

    fn as_any(&self) -> &dyn Any;
}

pub trait DenseId: Copy {
    fn from_index(i: u32) -> Self;
    fn index(self) -> usize;
}

macro_rules! dense {
    ($($id:ty),*) => {$(
        impl DenseId for $id {
            fn from_index(i: u32) -> Self {
                Self(i)
            }

            fn index(self) -> usize {
                self.0 as usize
            }
        }
    )*};
}

dense!(
    CommandId,
    KeymapId,
    StateId,
    ModeId,
    OptionId,
    FaceId,
    NamespaceId
);

/// Definitions with dense ids, never reused, and a name index both ways.
pub struct Defs<I, D> {
    items: Vec<D>,
    keys: Vec<Arc<str>>,
    names: HashMap<Arc<str>, I>,
    changes: Rc<Cell<u64>>,
    _id: PhantomData<fn() -> I>,
}

impl<I, D> Default for Defs<I, D> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            keys: Vec::new(),
            names: HashMap::new(),
            changes: Rc::default(),
            _id: PhantomData,
        }
    }
}

impl<I, D: fmt::Debug> fmt::Debug for Defs<I, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(&self.items).finish()
    }
}

impl<I: DenseId, D> Defs<I, D> {
    /// Adds `d` under `name` and returns its id, or `None` if the name is taken or ids ran out.
    pub fn insert(&mut self, name: Arc<str>, d: D) -> Option<I> {
        if self.names.contains_key(&name) {
            return None;
        }
        let id = self.next_id()?;
        self.changed();
        self.items.push(d);
        self.keys.push(Arc::clone(&name));
        self.names.insert(name, id);
        Some(id)
    }

    pub fn next_id(&self) -> Option<I> {
        u32::try_from(self.items.len()).ok().map(I::from_index)
    }

    /// Frees the name only if it still names `id`. The definition stays at its original ID.
    pub fn forget(&mut self, name: &str, id: I)
    where
        I: PartialEq,
    {
        if self.names.get(name) == Some(&id) {
            self.changed();
            self.names.remove(name);
        }
    }

    /// Invalidate cached lookups on insertion, removal and even mutable access.
    pub fn changes(&self) -> Rc<Cell<u64>> {
        Rc::clone(&self.changes)
    }

    fn changed(&self) {
        self.changes.set(self.changes.get().wrapping_add(1));
    }

    pub fn get(&self, id: I) -> Option<&D> {
        self.items.get(id.index())
    }

    pub fn get_mut(&mut self, id: I) -> Option<&mut D> {
        self.changed();
        self.items.get_mut(id.index())
    }

    pub fn id(&self, name: &str) -> Option<I> {
        self.names.get(name).copied()
    }

    /// A forgotten ID still has a definition, but its old name may now identify a different one.
    pub fn name_of(&self, id: I) -> Option<&Arc<str>>
    where
        I: PartialEq,
    {
        let name = self.keys.get(id.index())?;
        (self.names.get(name) == Some(&id)).then_some(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = (I, &D)> {
        self.items
            .iter()
            .enumerate()
            .map(|(i, d)| (I::from_index(i as u32), d))
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl Defs<CommandId, CommandDef> {
    pub fn unavailable(&self, name: &str) -> Option<&Arc<str>> {
        self.get(self.id(name)?)?.unavailable.as_ref()
    }

    /// Leaves the id reserved and withdraws any aliases until the target returns.
    pub fn remove_command(&mut self, id: CommandId) {
        if let Some(slot) = self.get_mut(id) {
            *slot = CommandDef::removed(id, Arc::clone(&slot.name));
            self.refresh_aliases(id);
        }
    }

    pub fn alias_chain<'a>(&'a self, def: &'a CommandDef) -> impl Iterator<Item = &'a CommandDef> {
        std::iter::successors(Some(def), move |d| match &d.handler {
            Handler::Alias(alias) => self.get(alias.target),
            _ => None,
        })
    }

    fn would_cycle(&self, id: CommandId, def: &CommandDef) -> bool {
        self.alias_chain(def).skip(1).any(|target| target.id == id)
    }

    fn refresh_aliases(&mut self, changed: CommandId) {
        for i in 0..self.items.len() {
            let def = &self.items[i];
            let Handler::Alias(alias) = &def.handler else {
                continue;
            };
            // Read the final target directly, independent of the aliases' registration order.
            let Some(of) = self.alias_chain(def).skip_while(|d| d.id != changed).last() else {
                continue;
            };
            let place = of.place.clone();
            let doc = place.document(&alias.doc);
            let unavailable = of.unavailable.clone();
            let (flags, delsel) = (of.flags, of.delsel);
            let def = &mut self.items[i];
            def.place = place;
            def.unavailable = unavailable;
            def.doc = doc;
            def.flags = flags;
            def.delsel = delsel;
        }
    }
}

/// One replacement in a slot. Withdrawing a covered registration passes its saved value
/// to its successor. Only the newest registration changes the live slot on rollback.
struct Replacement<K, T> {
    key: K,
    unit: UnitId,
    previous: Option<T>,
}

impl<K: Eq, T> Replacement<K, T> {
    fn withdraw(saved: &mut Vec<Self>, key: &K, unit: UnitId) -> Option<Self> {
        let i = saved.iter().rposition(|r| r.key == *key && r.unit == unit)?;
        let old = saved.remove(i);
        if let Some(next) = saved[i..].iter_mut().find(|r| r.key == *key) {
            next.previous = old.previous;
            None
        } else {
            Some(old)
        }
    }
}

struct Chain<K, T>(Vec<Replacement<K, T>>);

/// The only unit holding this replacement, if rolling it back would empty the chain.
pub fn sole_replacement<K: Eq + 'static, T: 'static>(ed: &Editor, key: &K) -> Option<UnitId> {
    let mut held = ed.ext.get::<Chain<K, T>>()?.0.iter().filter(|r| r.key == *key);
    let unit = held.next()?.unit;
    held.next().is_none().then_some(unit)
}

impl<K, T> Default for Chain<K, T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

type HookList<T> = fn(&mut Hooks) -> (&mut Vec<Rc<T>>, &mut Vec<UnitId>);

#[derive(Default)]
pub struct Hooks {
    /// Without a completer, prompts take plain text.
    pub prompt_completer: Option<Rc<dyn PromptCompleter>>,
    /// Without a proposal sink, `Review` falls back to `Prompt`.
    pub proposal_sink: Option<Rc<dyn ProposalSink>>,
    pub external_apply: Option<Rc<dyn ExternalApplyHook>>,
    pub decorators: Vec<InstalledDecorator>,
    pub background: Vec<BackgroundStep>,
    pub dispatch: DispatchHooks,
    pub script_host: Option<Rc<dyn ScriptHost>>,
    pub term_router: Option<Rc<dyn TermRouter>>,
    pub term_starter: Option<Rc<dyn TermStarter>>,
    pub dir_visitor: Option<Rc<dyn DirVisitor>>,
    owners: HashMap<&'static str, UnitId>,
    /// Registration order distinguishes multiple installations of the same hook.
    next_registration: u64,
    saved_steps: Vec<Replacement<&'static str, BackgroundStep>>,
    post_units: Vec<UnitId>,
    observer_units: Vec<UnitId>,
    pending_units: Vec<UnitId>,
}

impl fmt::Debug for Hooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hooks")
            .field("prompt_completer", &self.prompt_completer.is_some())
            .field("proposal_sink", &self.proposal_sink.is_some())
            .field("external_apply", &self.external_apply.is_some())
            .field("decorators", &self.decorators.len())
            .field("background", &self.background)
            .field("script_host", &self.script_host.is_some())
            .field("term_router", &self.term_router.is_some())
            .field("term_starter", &self.term_starter.is_some())
            .field("dir_visitor", &self.dir_visitor.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
pub struct Registry {
    pub commands: Defs<CommandId, CommandDef>,
    pub keymaps: Defs<KeymapId, Keymap>,
    pub layers: Vec<LayerDef>,
    pub states: Defs<StateId, StateDef>,
    pub modes: Defs<ModeId, ModeDef>,
    pub options: Defs<OptionId, OptionDef>,
    pub faces: Defs<FaceId, FaceSpec>,
    /// Decoration namespaces with their rank in the drawing order.
    pub namespaces: Defs<NamespaceId, i32>,
    pub subscriptions: Subscriptions,
    pub buffer_kinds: Vec<BufferKindDef>,
    saved_kinds: Vec<Replacement<Arc<str>, BufferKindDef>>,
    saved_commands: Vec<Replacement<CommandId, CommandDef>>,
    pub api_methods: Vec<Box<dyn ApiMethodErased>>,
    pub lua_modules: Vec<Box<dyn LuaModuleErased>>,
    pub hooks: Hooks,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field("commands", &self.commands.len())
            .field("keymaps", &self.keymaps.len())
            .field("modes", &self.modes.len())
            .field("options", &self.options.len())
            .field("hooks", &self.hooks)
            .finish_non_exhaustive()
    }
}

/// Record undo actions per load unit. Command and keymap IDs survive rollback.
pub struct Registrar<'a> {
    ed: &'a mut Editor,
    unit: UnitId,
    class: OwnerClass,
}

impl<'a> Registrar<'a> {
    pub fn new(ed: &'a mut Editor, unit: UnitId, class: OwnerClass) -> Self {
        Self { ed, unit, class }
    }

    pub fn unit(&self) -> UnitId {
        self.unit
    }

    pub fn class(&self) -> OwnerClass {
        self.class
    }

    pub fn editor(&mut self) -> &mut Editor {
        self.ed
    }

    /// A definition can replace a non-alias placeholder. Rollback leaves the ID reserved.
    pub fn command(&mut self, d: CommandDef) -> Result<CommandId, RegisterError> {
        self.command_replacing(d, |_| false)
    }

    /// Allow another unit's definition to be replaced when its owner is eligible.
    /// Rollback leaves a placeholder if restoration would create an alias cycle.
    pub fn command_replacing(
        &mut self,
        mut d: CommandDef,
        replaceable: impl Fn(UnitId) -> bool,
    ) -> Result<CommandId, RegisterError> {
        if d.doc.trim().is_empty() {
            return Err(RegisterError::Invalid(Arc::from(format!(
                "command `{}` has no documentation",
                d.name
            ))));
        }
        d.owner = self.unit;
        let commands = &mut self.ed.reg.commands;
        if let Some(id) = commands.id(&d.name) {
            if commands.would_cycle(id, &d) {
                return Err(RegisterError::Invalid(Arc::from(format!(
                    "cyclic alias `{}`",
                    d.name
                ))));
            }
            let Some(existing) = commands.get_mut(id) else {
                return Err(RegisterError::Unknown {
                    what: "command",
                    name: d.name,
                });
            };
            let placeholder = existing.flags.contains(CmdFlags::PLACEHOLDER)
                && !matches!(existing.handler, Handler::Alias(_));
            if !placeholder && (existing.owner == self.unit || !replaceable(existing.owner)) {
                return Err(RegisterError::Duplicate {
                    what: "command",
                    name: d.name,
                });
            }
            d.id = id;
            let previous = std::mem::replace(existing, d);
            commands.refresh_aliases(id);
            let unit = self.unit;
            self.ed.reg.saved_commands.push(Replacement {
                key: id,
                unit,
                previous: Some(previous),
            });
            self.record(move |cx| {
                let ed = cx.editor();
                let Some(previous) =
                    Replacement::withdraw(&mut ed.reg.saved_commands, &id, unit).and_then(|r| r.previous)
                else {
                    return;
                };
                let placeholder = previous.flags.contains(CmdFlags::PLACEHOLDER)
                    && !matches!(previous.handler, Handler::Alias(_));
                let back = (placeholder || ed.units.is_open(previous.owner))
                    && !ed.reg.commands.would_cycle(id, &previous);
                if let Some(slot) = ed.reg.commands.get_mut(id).filter(|c| c.owner == unit) {
                    if back {
                        *slot = previous;
                        ed.reg.commands.refresh_aliases(id);
                    } else {
                        ed.reg.commands.remove_command(id);
                    }
                }
            });
            return Ok(id);
        }
        let id = commands.next_id().ok_or_else(|| too_many("commands"))?;
        d.id = id;
        let name = Arc::clone(&d.name);
        commands
            .insert(Arc::clone(&name), d)
            .ok_or(RegisterError::Duplicate {
                what: "command",
                name,
            })?;
        let unit = self.unit;
        self.record(move |cx| {
            let commands = &mut cx.editor().reg.commands;
            if commands.get(id).is_some_and(|c| c.owner == unit) {
                commands.remove_command(id);
            }
        });
        Ok(id)
    }

    /// Reserve a stable ID so a keymap can remap a command before registration.
    pub fn command_id(&mut self, name: &str) -> Result<CommandId, RegisterError> {
        let commands = &mut self.ed.reg.commands;
        if let Some(id) = commands.id(name) {
            return Ok(id);
        }
        let id = commands.next_id().ok_or_else(|| too_many("commands"))?;
        let name: Arc<str> = Arc::from(name);
        commands
            .insert(Arc::clone(&name), CommandDef::removed(id, Arc::clone(&name)))
            .ok_or(RegisterError::Duplicate {
                what: "command",
                name,
            })
    }

    /// Declares the map for this unit. Rolling back the unit removes its declaration,
    /// but the id survives because other units may already have bindings in the map.
    pub fn keymap(&mut self, name: &str) -> KeymapId {
        let id = self.keymap_id(name);
        self.declare_keymap(id);
        id
    }

    /// `unknown_keymaps` reports bindings in maps that no unit declares.
    pub fn declare_keymap(&mut self, id: KeymapId) {
        let unit = self.unit;
        if let Some(map) = self.ed.reg.keymaps.get_mut(id)
            && !map.declared_by.contains(&unit)
        {
            map.declared_by.push(unit);
            self.record(move |cx| {
                if let Some(map) = cx.editor().reg.keymaps.get_mut(id) {
                    map.declared_by.retain(|owner| *owner != unit);
                }
            });
        }
    }

    /// A layout can change while the unit watching its options stays loaded.
    pub fn undeclare_keymaps(&mut self) {
        let unit = self.unit;
        for map in &mut self.ed.reg.keymaps.items {
            map.declared_by.retain(|owner| *owner != unit);
        }
        crate::keymap::places::release_places(self.ed, unit);
    }

    /// Gets or creates an id without declaring the map. A reference can precede its definition.
    pub fn keymap_id(&mut self, name: &str) -> KeymapId {
        self.ensure_keymap(name, false)
    }

    /// Base bindings declare maps because shipped key files can introduce them by binding keys.
    pub(crate) fn binding_keymap(&mut self, name: &str) -> KeymapId {
        if self.class == OwnerClass::Base {
            self.keymap(name)
        } else {
            self.keymap_id(name)
        }
    }

    /// The intermediate map for a multi-key binding. Help lists its keys under the enclosing map.
    pub(crate) fn prefix_keymap(&mut self, name: &str) -> KeymapId {
        self.ensure_keymap(name, true)
    }

    /// Only a definition knows whether the map still belongs to the same kind of place.
    pub(crate) fn reclaim_keymap(&mut self, name: &str, holder: crate::keymap::places::Holder) {
        let keymaps = &mut self.ed.reg.keymaps;
        let Some(id) = keymaps.id(name) else { return };
        let Some(previous) = keymaps.get(id).and_then(|map| map.retired) else {
            return;
        };
        if previous == holder {
            if let Some(map) = keymaps.get_mut(id) {
                map.retired = None;
            }
        } else {
            // Existing buffers still use the old definition and its prefix IDs.
            let prefix = format!("{name} ");
            keymaps
                .names
                .retain(|key, _| &**key != name && !key.starts_with(&prefix));
        }
        crate::keymap::map::bind_waiting(self.ed, id);
    }

    fn ensure_keymap(&mut self, name: &str, implicit_prefix: bool) -> KeymapId {
        let keymaps = &mut self.ed.reg.keymaps;
        if let Some(id) = keymaps.id(name) {
            return id;
        }
        let id = KeymapId(u32::try_from(keymaps.len()).unwrap_or(u32::MAX));
        // The name is free (checked above), so insertion can fail only if the ids run out.
        let name = Arc::from(name);
        let mut map = Keymap::new(id, Arc::clone(&name), Arc::from(""));
        map.implicit_prefix = implicit_prefix;
        let _ = keymaps.insert(name, map);
        id
    }

    /// Without a warning, the last file loaded would silently win.
    pub(crate) fn note_key_file_rebind(
        &mut self,
        map: &str,
        keys: &str,
        previous: Option<&(Binding, UnitId)>,
    ) {
        let Some((_, owner)) = previous else {
            return;
        };
        if self.class != OwnerClass::Base || *owner == self.unit {
            return;
        }
        let key_file = |id: UnitId| {
            self.ed
                .units
                .get(id)
                .map(|u| Arc::clone(&u.name))
                .filter(|name| name.starts_with(KEY_FILE_UNIT))
        };
        if let (Some(ours), Some(theirs)) = (key_file(self.unit), key_file(*owner)) {
            self.ed.messages.push(format!(
                "[ned][warning] {ours}: {map} {keys} replaces the binding of {theirs}"
            ));
        }
    }

    /// Rollback releases implicit prefixes once this class has no bindings below them.
    pub fn bind(&mut self, map: &str, keys: &str, b: Binding) -> Result<(), RegisterError> {
        crate::keymap::map::bind(self, map, keys, b).map(drop)
    }

    pub fn bind_printable(&mut self, map: &str, b: Binding) {
        let at = self.binding_keymap(map);
        let (class, unit) = (self.class, self.unit);
        let Ok(km) = self.keymap_mut(at) else {
            return;
        };
        let previous = km.set_printable(class, Some((b, unit)));
        self.ed.bindings_changed();
        self.record(move |cx| {
            let ed = cx.editor();
            let previous = restorable(ed, unit, previous);
            if let Some(km) = ed.reg.keymaps.get_mut(at)
                && km.printable_slot().held_by(class, unit)
            {
                km.set_printable(class, previous);
            }
            ed.bindings_changed();
        });
    }

    pub fn mode(&mut self, d: ModeDef) -> Result<ModeId, RegisterError> {
        crate::mode::def::register(self, d)
    }

    pub fn option(&mut self, d: OptionDef) -> Result<OptionId, RegisterError> {
        crate::option::def::register(self, d)
    }

    pub fn face(&mut self, name: &str, s: FaceSpec) -> FaceId {
        crate::face::spec::register(self, name, s)
    }

    /// Subscription IDs share an allocator with `ned.on`.
    pub fn on(&mut self, s: Subscription) -> SubId {
        crate::event::bus::subscribe(self, s)
    }

    pub fn buffer_kind(&mut self, k: BufferKindDef) {
        let name = Arc::clone(&k.name);
        let unit = self.unit;
        let kinds = &mut self.ed.reg.buffer_kinds;
        let previous = kinds
            .iter()
            .position(|kind| kind.name == name)
            .map(|i| kinds.remove(i));
        kinds.push(k);
        self.ed.reg.saved_kinds.push(Replacement {
            key: Arc::clone(&name),
            unit,
            previous,
        });
        self.record(move |cx| {
            let reg = &mut cx.editor().reg;
            if let Some(old) = Replacement::withdraw(&mut reg.saved_kinds, &name, unit) {
                reg.buffer_kinds.retain(|kind| kind.name != name);
                reg.buffer_kinds.extend(old.previous);
            }
        });
    }

    /// Reject duplicates without recording an inverse that could remove the original.
    pub fn api_method(&mut self, m: Box<dyn ApiMethodErased>) {
        let name = m.name();
        let methods = &mut self.ed.reg.api_methods;
        if methods.iter().any(|registered| registered.name() == name) {
            tracing::error!(
                target: "ned_core",
                "the ned-api method `{name}` is registered already; the second one is ignored"
            );
            return;
        }
        methods.push(m);
        self.record(move |cx| cx.editor().reg.api_methods.retain(|m| m.name() != name));
    }

    /// Features cannot share a namespace. Duplicate modules are logged and ignored.
    pub fn lua_module(&mut self, m: Box<dyn LuaModuleErased>) {
        let name = m.name();
        let modules = &mut self.ed.reg.lua_modules;
        if modules.iter().any(|registered| registered.name() == name) {
            tracing::error!(
                target: "ned_core",
                "the Lua namespace `ned.{name}` is registered already; the second one is ignored"
            );
            return;
        }
        modules.push(m);
        self.record(move |cx| cx.editor().reg.lua_modules.retain(|m| m.name() != name));
    }

    pub fn prompt_completer(&mut self, c: Rc<dyn PromptCompleter>) {
        self.install_hook("prompt_completer", |hooks| &mut hooks.prompt_completer, c);
    }

    pub fn proposal_sink(&mut self, s: Rc<dyn ProposalSink>) {
        self.install_hook("proposal_sink", |hooks| &mut hooks.proposal_sink, s);
    }

    pub fn external_apply(&mut self, h: Rc<dyn ExternalApplyHook>) {
        self.install_hook("external_apply", |hooks| &mut hooks.external_apply, h);
    }

    pub fn decorator(&mut self, ns: &str, d: Box<dyn ViewportDecorator>) {
        let ns = crate::decor::namespace(self.ed, ns);
        let hooks = &mut self.ed.reg.hooks;
        let id = hooks.next_registration;
        hooks.next_registration += 1;
        hooks.decorators.push(InstalledDecorator { id, ns, decorator: d });
        // The new highlights can affect every view on the next redisplay.
        self.ed.dirty_mut().all = true;
        self.record(move |cx| {
            let ed = cx.editor();
            ed.reg.hooks.decorators.retain(|d| d.id != id);
            ed.dirty_mut().all = true;
        });
    }

    /// Installs a background step. Latest wins per purpose.
    pub fn background(&mut self, purpose: &'static str, step: fn(&mut Cx<'_>)) {
        let unit = self.unit;
        let hooks = &mut self.ed.reg.hooks;
        let order = hooks.next_registration;
        hooks.next_registration += 1;
        let steps = &mut hooks.background;
        let previous = steps
            .iter()
            .position(|s| s.purpose == purpose)
            .map(|i| steps.remove(i));
        steps.push(BackgroundStep {
            purpose,
            step,
            owner: unit,
            order,
        });
        hooks.saved_steps.push(Replacement {
            key: purpose,
            unit,
            previous,
        });
        self.record(move |cx| {
            let hooks = &mut cx.editor().reg.hooks;
            if let Some(old) = Replacement::withdraw(&mut hooks.saved_steps, &purpose, unit) {
                let steps = &mut hooks.background;
                steps.retain(|s| s.order != order);
                if let Some(step) = old.previous {
                    let at = steps.partition_point(|s| s.order < step.order);
                    steps.insert(at, step);
                }
            }
        });
    }

    pub fn extension<T: 'static>(&mut self, v: T) {
        let previous = self.ed.ext.insert(v);
        self.replacing((), previous, |ed, previous| match previous {
            Some(previous) => {
                ed.ext.insert(previous);
            }
            None => {
                ed.ext.remove::<T>();
            }
        });
    }

    pub(crate) fn replacing<K, T>(
        &mut self,
        key: K,
        previous: T,
        restore: impl FnOnce(&mut Editor, T) + 'static,
    ) where
        K: Eq + Clone + 'static,
        T: 'static,
    {
        self.replacing_with_cx(key, previous, |cx, previous| restore(cx.editor(), previous));
    }

    /// Run `restore` only for the newest replacement. Earlier ones pass their saved value forward.
    pub fn replacing_with_cx<K, T>(
        &mut self,
        key: K,
        previous: T,
        restore: impl FnOnce(&mut Cx<'_>, T) + 'static,
    ) where
        K: Eq + Clone + 'static,
        T: 'static,
    {
        let unit = self.unit;
        self.ed.ext.get_or_default::<Chain<K, T>>().0.push(Replacement {
            key: key.clone(),
            unit,
            previous: Some(previous),
        });
        self.record(move |cx| {
            let ed = cx.editor();
            let chain = &mut ed.ext.get_or_default::<Chain<K, T>>().0;
            let removed = Replacement::withdraw(chain, &key, unit);
            if chain.is_empty() {
                ed.ext.remove::<Chain<K, T>>();
            }
            if let Some(previous) = removed.and_then(|r| r.previous) {
                restore(cx, previous);
            }
        });
    }

    pub fn arg_resolver(&mut self, r: Rc<dyn ArgResolver>) {
        self.install_hook("args", |hooks| &mut hooks.dispatch.args, r);
    }

    pub fn prefix_source(&mut self, p: Rc<dyn PrefixSource>) {
        self.install_hook("prefix", |hooks| &mut hooks.dispatch.prefix, p);
    }

    pub fn post_invocation(&mut self, h: Rc<dyn PostInvocationHook>) {
        self.add_hook(|h| (&mut h.dispatch.post, &mut h.post_units), h);
    }

    /// Observers also see nested invocations.
    /// An invocation can end without a callback (see [`InvocationObserver::end`]).
    pub fn invocation_observer(&mut self, o: Rc<dyn InvocationObserver>) {
        self.add_hook(|h| (&mut h.dispatch.observers, &mut h.observer_units), o);
    }

    /// The recorder replaces and clears this slot during definition and replay. It cannot be shared.
    pub fn macro_sink(&mut self, s: Rc<dyn MacroSink>) {
        self.install_hook("macros", |hooks| &mut hooks.dispatch.macros, s);
    }

    pub fn lossage_sink(&mut self, s: Rc<dyn LossageSink>) {
        self.install_hook("lossage", |hooks| &mut hooks.dispatch.lossage, s);
    }

    pub fn pending_keys(&mut self, h: Rc<dyn PendingKeysHook>) {
        self.add_hook(|h| (&mut h.dispatch.pending, &mut h.pending_units), h);
    }

    pub fn pointer_sink(&mut self, s: Rc<dyn PointerSink>) {
        self.install_hook("pointer", |hooks| &mut hooks.dispatch.pointer, s);
    }

    pub fn preedit_sink(&mut self, s: Rc<dyn PreeditSink>) {
        self.install_hook("preedit", |hooks| &mut hooks.dispatch.preedit, s);
    }

    pub fn script_host(&mut self, h: Rc<dyn ScriptHost>) {
        self.install_hook("script_host", |hooks| &mut hooks.script_host, h);
    }

    pub fn term_router(&mut self, r: Rc<dyn TermRouter>) {
        self.install_hook("term_router", |hooks| &mut hooks.term_router, r);
    }

    pub fn term_starter(&mut self, s: Rc<dyn TermStarter>) {
        self.install_hook("term_starter", |hooks| &mut hooks.term_starter, s);
    }

    pub fn dir_visitor(&mut self, v: Rc<dyn DirVisitor>) {
        self.install_hook("dir_visitor", |hooks| &mut hooks.dir_visitor, v);
    }

    pub(crate) fn record(&mut self, inverse: impl FnOnce(&mut Cx<'_>) + 'static) {
        self.ed.units.record(self.unit, Box::new(inverse));
    }

    /// The position of a hook belongs to its registration, even when another unit shares the Rc.
    fn add_hook<T: ?Sized + 'static>(&mut self, list: HookList<T>, hook: Rc<T>) {
        let unit = self.unit;
        let (hooks, owners) = list(&mut self.ed.reg.hooks);
        hooks.push(hook);
        owners.push(unit);
        self.record(move |cx| {
            let (hooks, owners) = list(&mut cx.editor().reg.hooks);
            if let Some(i) = owners.iter().rposition(|owner| *owner == unit) {
                owners.remove(i);
                hooks.remove(i);
            }
        });
    }

    /// Restore the previous hook only if the slot still holds `new`.
    fn install_hook<T: ?Sized + 'static>(
        &mut self,
        name: &'static str,
        slot: fn(&mut Hooks) -> &mut Option<Rc<T>>,
        new: Rc<T>,
    ) {
        let installed = Rc::clone(&new);
        let hooks = &mut self.ed.reg.hooks;
        let previous = slot(hooks).replace(new);
        let previous_owner = hooks.owners.insert(name, self.unit);
        self.replacing(name, (previous, previous_owner), move |ed, (previous, owner)| {
            let hooks = &mut ed.reg.hooks;
            let current = slot(hooks);
            if !current.as_ref().is_some_and(|c| Rc::ptr_eq(c, &installed)) {
                return;
            }
            *current = previous;
            match owner {
                Some(owner) => hooks.owners.insert(name, owner),
                None => hooks.owners.remove(name),
            };
        });
    }

    fn keymap_mut(&mut self, id: KeymapId) -> Result<&mut Keymap, RegisterError> {
        self.ed
            .reg
            .keymaps
            .get_mut(id)
            .ok_or_else(|| RegisterError::Unknown {
                what: "keymap",
                name: Arc::from(format!("#{}", id.0)),
            })
    }
}

pub const KEY_FILE_UNIT: &str = "keys ";

fn restorable(ed: &Editor, unit: UnitId, previous: Option<(Binding, UnitId)>) -> Option<(Binding, UnitId)> {
    previous.filter(|(_, owner)| *owner == unit || ed.units.is_open(*owner))
}

pub(crate) fn too_many(what: &str) -> RegisterError {
    RegisterError::Invalid(Arc::from(format!("too many {what}")))
}

impl fmt::Debug for Registrar<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registrar")
            .field("unit", &self.unit)
            .field("class", &self.class)
            .finish_non_exhaustive()
    }
}

/// `ned-app` registers features in `features.rs` before `init.lua` runs.
pub trait Feature: 'static {
    fn name(&self) -> &'static str;

    fn register(&self, reg: &mut Registrar<'_>) -> Result<(), RegisterError>;

    /// Starts the feature after the built-in key files run, before `init.lua`. Services can wait
    /// for `startup.idle` or first use.
    /// If startup fails, the editor continues without this feature.
    fn start(&self, cx: &mut Cx<'_>) -> Result<(), StartError> {
        let _ = cx;
        Ok(())
    }

    /// Shutdown shares the two-second exit deadline.
    fn shutdown(&self, cx: &mut Cx<'_>) -> LocalBoxFuture<'static, ()> {
        let _ = cx;
        Box::pin(async {})
    }
}
