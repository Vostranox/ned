// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Key resolution under `AsyncCx::read`. The budget is ≤ 5 µs per key at ten layers.
//! Prefixes merge across layers and parents until the first non-prefix binding,
//! which wins only if no prefix came first. A map's `[t]` beats specific keys in later maps.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

use ned_base::{BufferId, CommandId, KeymapId, ModeId, StateId, UnitId, ViewId};
use ned_display::{FnKey, Key, KeyCode, KeyOrText, KeySeq, Mods, parse_keys};
use smallvec::SmallVec;

pub use super::layer::GLOBAL_MAP;
use super::layer::{self, Layer, LayerKind, Layers, Where};
use super::map::{Binding, BoundSlot, KeyScript, Keymap, MAX_PARENT_DEPTH, Predicate, PrefixScale, Slot};
use super::printable::printable_text;
use super::repeat::Repeat;
use super::{Engine, prefix_arg, transient};
use crate::command::StaticPlace;
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdFlags, CmdResult, CommandDef, Handler};
use crate::command::invocation::{Invocation, Prefix};
use crate::command::lazy;
use crate::cx::{AsyncCx, Cx, ReadCx};
use crate::editor::Editor;
use crate::prompt::buffer::{in_secret, is_masked};
use crate::registry::{OwnerClass, RegisterError, Registrar};
use crate::value::{ScriptError, Value};

crate::declare_options! {
    /// Keys that do what another key does wherever they are not bound themselves, each a chord: `{ ["C-i"]
    /// = "TAB" }` makes an unbound `C-i` run what `TAB` runs in the maps in force, in every state and
    /// prompt, while a map that binds `C-i` keeps its own (`C-m`, `C-i` and `C-[` are chords of their
    /// own, apart from Return, Tab and Escape). The Advantage360 scheme sets `C-i` to `TAB`; the emacs scheme
    /// `C-m`, `C-i` and `C-[` to `RET`, `TAB` and `ESC`, as Emacs reads them. The default table is empty.
    pub FALLBACKS: BTreeMap<Arc<str>, Arc<str>> = "keys.fallbacks", default BTreeMap::new(),
        scopes GLOBAL, flags PERSIST,
        example BTreeMap::from([(Arc::from("C-m"), Arc::from("RET")), (Arc::from("C-i"), Arc::from("TAB"))]),
        apply check_fallbacks;
}

fn check_fallbacks(_cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Map(entries)) = args.first() else {
        return Ok(Value::Nil);
    };
    for (key, fallback) in entries.iter() {
        let fallback = fallback.as_str().unwrap_or_default();
        for keys in [&**key, fallback] {
            if chord(keys).is_none() {
                return Err(CmdError::user(format!(
                    "{keys:?} is not one key (`[\"C-i\"] = \"TAB\"`)"
                )));
            }
        }
    }
    Ok(Value::Nil)
}

pub(crate) fn chord(keys: &str) -> Option<Key> {
    match parse_keys(keys).ok()?.keys() {
        [key] => Some(*key),
        _ => None,
    }
}

fn option_fallback(ed: &Editor, key: Key) -> Option<Key> {
    let table = crate::option::opt(ed, FALLBACKS, BufferId::default(), ViewId::default());
    if table.is_empty() {
        return None;
    }
    table
        .iter()
        .find(|(from, _)| chord(from) == Some(key))
        .and_then(|(_, to)| chord(to))
}

/// Even a failed sequence needs a command when the prefix source must settle
/// an ended transient or consume the prefix argument.
pub const UNDEFINED_COMMAND: &str = "keymap.undefined";

#[derive(Clone, Debug, PartialEq)]
pub enum Resolution {
    Command {
        command: CommandId,
        keys: KeySeq,
        /// Only the printable slot passes the text produced by the keyboard layout.
        text: Option<Box<str>>,
        /// Whether the key was found by dropping Shift or converting a letter to lower case.
        shift_translated: bool,
        args: Option<Arc<[Value]>>,
        prefix: Option<PrefixScale>,
        repeat: Option<Repeat>,
        /// The local map bound or remapped the command. Dispatch checks `holder` too
        /// when distinguishing prompt helpers from launchers.
        local: bool,
        /// The effective map after remapping, or `None` for [`UNDEFINED_COMMAND`].
        holder: Option<KeymapId>,
    },
    /// Resolve the sequence again after loading the package, before counting it as complete.
    Lazy(CommandId),
    Prefix(KeySeq),
    Undefined(KeySeq),
    Unknown {
        keys: KeySeq,
        name: Arc<str>,
    },
    /// A predicate or pending prefix was interrupted. The key is dropped, with no fall-through.
    Aborted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Unresolved {
    Undefined(String),
    NotDefined(Arc<str>),
    Quit,
}

/// `Messages` retains this text, so mask keys typed in secret prompts.
pub fn undefined_text(keys: &KeySeq, masked: bool) -> String {
    if masked {
        "The key is undefined".to_owned()
    } else {
        format!("{keys} is undefined")
    }
}

pub struct KeyCtx<'a> {
    ed: &'a Editor,
    view: Option<ViewId>,
    buffer: BufferId,
    keys: &'a [Key],
}

impl<'a> KeyCtx<'a> {
    pub(crate) fn outside(ed: &'a Editor, view: ViewId, buffer: BufferId) -> Self {
        KeyCtx {
            ed,
            view: Some(view),
            buffer,
            keys: &[],
        }
    }
    pub fn editor(&self) -> &Editor {
        self.ed
    }

    pub fn view(&self) -> Option<ViewId> {
        self.view
    }

    pub fn buffer(&self) -> BufferId {
        self.buffer
    }

    /// Includes the key being looked up. Empty for layer conditions.
    pub fn keys(&self) -> &[Key] {
        self.keys
    }

    pub fn state(&self) -> Option<StateId> {
        self.ed.buffers.get(self.buffer).map(|b| b.modal.state)
    }

    pub fn mode(&self) -> Option<ModeId> {
        self.ed.buffers.get(self.buffer).map(|b| b.major)
    }

    pub fn prefix(&self) -> Prefix {
        prefix_arg::armed(self.ed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Via {
    Key,
    Default,
    Printable,
}

#[derive(Clone, Debug)]
pub struct Found {
    pub binding: Binding,
    pub map: KeymapId,
    pub class: OwnerClass,
    pub unit: UnitId,
    pub via: Via,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Command(CommandId),
    Prefix,
    /// Nothing, or an explicit `Undefined`.
    Undefined,
    Unknown(Arc<str>),
    Aborted,
}

#[derive(Clone, Debug)]
pub struct Remapped {
    pub from: CommandId,
    pub layer: Layer,
    pub found: Found,
}

#[derive(Clone, Debug)]
pub struct Source {
    pub layer: Layer,
    /// The binding before the remap pass.
    pub found: Found,
    /// The key that found the binding. A fallback (`TAB` for `C-i`) replaces the typed key.
    /// `None` when the printable slot took text with no corresponding key.
    pub key: Option<Key>,
    pub shift_translated: bool,
    pub remap: Option<Remapped>,
}

impl Source {
    pub fn effective(&self) -> &Found {
        self.remap.as_ref().map_or(&self.found, |r| &r.found)
    }

    /// The slot that supplied the effective binding, including a command remap.
    pub fn effective_slot(&self) -> Option<BoundSlot> {
        if let Some(remap) = &self.remap {
            return Some(BoundSlot::Remap(remap.from));
        }
        Some(match self.found.via {
            Via::Key => BoundSlot::Key(self.key?),
            Via::Default => BoundSlot::Default,
            Via::Printable => BoundSlot::Printable,
        })
    }

    fn is_local(&self) -> bool {
        self.layer.kind == LayerKind::Local
            || self
                .remap
                .as_ref()
                .is_some_and(|r| r.layer.kind == LayerKind::Local)
    }

    /// A remap inherits the key's prefix scale unless it supplies its own.
    pub fn prefix_scale(&self) -> Option<PrefixScale> {
        let scale = |b: &Binding| match b {
            Binding::Command(call) => call.prefix,
            _ => None,
        };
        self.remap
            .as_ref()
            .and_then(|r| scale(&r.found.binding))
            .or_else(|| scale(&self.found.binding))
    }

    /// A remap inherits the key's repeat rule unless it supplies its own.
    pub fn repeat(&self) -> Option<Repeat> {
        let repeat = |b: &Binding| match b {
            Binding::Command(call) => call.repeat,
            _ => None,
        };
        self.remap
            .as_ref()
            .and_then(|r| repeat(&r.found.binding))
            .or_else(|| repeat(&self.found.binding))
    }
}

#[derive(Clone, Debug)]
pub struct Lookup {
    /// The keys, with a fallback key in place of the typed one.
    pub keys: KeySeq,
    pub outcome: Outcome,
    /// Highest-priority map accepting a continuation when this is a prefix.
    pub prefix_map: Option<KeymapId>,
    pub source: Option<Source>,
}

impl Lookup {
    pub(super) fn selects_with_shift(&self, ed: &Editor) -> bool {
        matches!(self.outcome, Outcome::Command(id) if ed.reg.commands.get(id)
            .is_some_and(|def| def.flags.contains(CmdFlags::SHIFT_SELECT)))
    }

    /// Help must preserve Shift when it turns a motion into a selection.
    pub fn extends_selection(&self, ed: &Editor) -> bool {
        self.source.as_ref().is_some_and(|source| source.shift_translated) && self.selects_with_shift(ed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LookupOpts {
    pub fallbacks: bool,
    /// Initial state detection excludes this layer.
    pub modal: bool,
    pub transients: bool,
}

impl Default for LookupOpts {
    fn default() -> Self {
        Self {
            fallbacks: true,
            modal: true,
            transients: true,
        }
    }
}

/// Inside `update` there is no `Door`, so only `Predicate::Key` can hold.
#[derive(Clone, Copy)]
struct Door<'a> {
    rcx: &'a ReadCx<'a>,
    core: &'a AsyncCx,
}

/// Excludes layers whose predicates require a read context.
pub fn active_maps(ed: &Editor, view: ViewId) -> SmallVec<[KeymapId; 4]> {
    let Some(at) = Where::of(ed, view) else {
        return SmallVec::new();
    };
    Resolver::new(&at, None, LookupOpts::default())
        .map(|r| r.layers.iter().map(|l| l.keymap).collect())
        .unwrap_or_default()
}

/// An interrupt cancels a pending prefix only if the key has no binding.
pub fn resolve(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    pending: &[Key],
    input: &KeyOrText,
) -> Resolution {
    let ed = rcx.editor();
    let typed = keys(pending, input.key());
    let Some(at) = Where::of(ed, view) else {
        return Resolution::Undefined(typed);
    };
    let door = Door { rcx, core };
    let looked = Resolver::new(&at, Some(door), LookupOpts::default()).and_then(|r| {
        let looked = r.look(pending, input)?;
        Ok((r, looked))
    });
    let (resolver, looked) = match looked {
        Ok(found) => found,
        Err(Aborted) => return complete(&at, None, None, Resolution::Aborted, typed, false),
    };
    match looked.outcome {
        Outcome::Prefix => return Resolution::Prefix(looked.keys),
        Outcome::Command(command) if lazy::package_of(ed, command).is_some() => {
            return Resolution::Lazy(command);
        }
        _ => {}
    }
    let winner = looked.source.as_ref();
    let resolution = if !pending.is_empty() && winner.is_none() && core.runtime().gate.interrupts(input) {
        Resolution::Aborted
    } else {
        resolution_of(&looked, input)
    };
    let text = input.key().is_none();
    complete(&at, Some(&resolver), winner, resolution, looked.keys, text)
}

/// Unlike dispatch, lookup leaves transients and the prefix argument alone.
pub fn lookup(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, keys: &[Key], opts: LookupOpts) -> Lookup {
    lookup_with(
        rcx.editor(),
        Some(Door { rcx, core }),
        view,
        keys,
        opts,
        |r, pending, last| r.raw_lookup(pending, last),
    )
}

/// Resolves the last key after an already translated prefix, as in dispatch. Only
/// key predicates run while the caller holds the editor. For a typed sequence use [`lookup`].
pub fn lookup_in(ed: &Editor, view: ViewId, keys: &[Key], opts: LookupOpts) -> Lookup {
    lookup_with(ed, None, view, keys, opts, |r, pending, last| {
        r.look(pending, &KeyOrText::Chord(last))
    })
}

fn lookup_with(
    ed: &Editor,
    door: Option<Door<'_>>,
    view: ViewId,
    keys: &[Key],
    opts: LookupOpts,
    lookup: impl FnOnce(&Resolver<'_, '_>, &[Key], Key) -> Result<Lookup, Aborted>,
) -> Lookup {
    let typed = KeySeq::Keys(keys.iter().copied().collect());
    let Some((&last, pending)) = keys.split_last() else {
        return unbound(typed);
    };
    let Some(at) = Where::of(ed, view) else {
        return unbound(typed);
    };
    match Resolver::new(&at, door, opts).and_then(|r| lookup(&r, pending, last)) {
        Ok(found) => found,
        Err(Aborted) => Lookup {
            keys: typed,
            outcome: Outcome::Aborted,
            prefix_map: None,
            source: None,
        },
    }
}

pub(crate) fn with_buffer<R>(
    ed: &Editor,
    buffer: BufferId,
    f: impl FnOnce(&Resolver<'_, '_>) -> R,
) -> Option<R> {
    let at = Where::of_buffer(ed, buffer)?;
    let resolver = Resolver::new(&at, None, LookupOpts::default()).ok()?;
    Some(f(&resolver))
}

/// Guess the initial state without the modal layer or transients. Only key predicates can hold.
pub fn command_outside_modal(ed: &Editor, buffer: BufferId, key: Key) -> Option<CommandId> {
    let at = Where::of_buffer(ed, buffer)?;
    let opts = LookupOpts {
        fallbacks: true,
        modal: false,
        transients: false,
    };
    let looked = Resolver::new(&at, None, opts)
        .and_then(|r| r.look(&[], &KeyOrText::Chord(key)))
        .ok()?;
    match looked.outcome {
        Outcome::Command(command) => Some(command),
        _ => None,
    }
}

pub fn layers(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId) -> Layers {
    let Some(at) = Where::of(rcx.editor(), view) else {
        return Layers::new();
    };
    Resolver::new(&at, Some(Door { rcx, core }), LookupOpts::default())
        .map(|r| r.layers)
        .unwrap_or_default()
}

/// A Lua condition can narrow a named predicate to one sequence. Evaluate it with the
/// same keys, without resolving layers again (a layer may itself have a condition).
pub fn predicate_matches(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: Option<ViewId>,
    buffer: BufferId,
    keys: &[Key],
    predicate: &Predicate,
) -> bool {
    let ed = rcx.editor();
    let at = match view {
        Some(view) => Where::of(ed, view).filter(|at| at.buffer_id() == buffer),
        None => Where::of_buffer(ed, buffer),
    };
    let Some(at) = at else { return false };
    let resolver = Resolver {
        at: Some(at),
        door: Some(Door { rcx, core }),
        ..Resolver::assuming(ed)
    };
    resolver.holds(predicate, keys).unwrap_or(false)
}

fn complete(
    at: &Where<'_>,
    resolver: Option<&Resolver<'_, '_>>,
    winner: Option<&Source>,
    resolution: Resolution,
    keys: KeySeq,
    text: bool,
) -> Resolution {
    let Some(engine) = at.engine else {
        return resolution;
    };
    let ed = at.ed;
    let report = match &resolution {
        Resolution::Command { .. } | Resolution::Prefix(_) | Resolution::Lazy(_) => None,
        Resolution::Undefined(keys) => {
            let masked = at.view.is_some_and(|view| is_masked(ed, view));
            Some(Unresolved::Undefined(undefined_text(keys, masked)))
        }
        Resolution::Unknown { name, .. } => Some(Unresolved::NotDefined(Arc::clone(name))),
        Resolution::Aborted => Some(Unresolved::Quit),
    };
    // Asked before the sequence counts: the argument armed for this sequence is the one it consumes.
    let consumed_prefix = engine.armed().is_given();
    let completed = Completed {
        resolver,
        winner,
        keys: keys.keys(),
        text,
    };
    let ended = engine.transients.complete(ed, at.view, &completed, report);
    let runs_nothing = !matches!(resolution, Resolution::Command { .. });
    if runs_nothing
        && (ended || consumed_prefix)
        && let Some(command) = ed.reg.commands.id(UNDEFINED_COMMAND)
    {
        return Resolution::Command {
            command,
            keys,
            text: None,
            shift_translated: false,
            args: None,
            prefix: None,
            repeat: None,
            local: false,
            holder: None,
        };
    }
    resolution
}

struct Completed<'r, 'w, 'e> {
    resolver: Option<&'r Resolver<'w, 'e>>,
    winner: Option<&'r Source>,
    keys: &'r [Key],
    /// Whether text without a key (an IME commit, a paste, a drop) completed it.
    text: bool,
}

impl transient::Sequence for Completed<'_, '_, '_> {
    fn winner(&self) -> Option<&Binding> {
        self.winner.map(|s| &s.found.binding)
    }
    fn effective(&self) -> Option<&Binding> {
        self.winner.map(|s| &s.effective().binding)
    }

    fn own_binding(&self, keymap: KeymapId) -> Option<Binding> {
        let resolver = self.resolver?;
        // An ignored continuation belongs to the menu's root guard. Navigation
        // has the same printable slot even though it doesn't bind the prefix.
        if let Some(winner) = self.winner
            && matches!(winner.found.binding, Binding::Undefined)
            && crate::menu::engine::letter_after_prefix(resolver.ed, winner.layer.keymap, self.keys)
            && let Hit::Binding(found) = resolver
                .composed(&[keymap], BoundSlot::Printable, self.keys, false, 0)
                .ok()?
        {
            return Some(found.binding.clone());
        }
        resolver.own_binding(keymap, self.keys, self.text).ok().flatten()
    }

    fn script_holds(&self, f: &dyn KeyScript) -> bool {
        self.resolver.is_some_and(|r| r.script_holds(f, self.keys))
    }
}

fn resolution_of(looked: &Lookup, input: &KeyOrText) -> Resolution {
    let keys = looked.keys.clone();
    match &looked.outcome {
        Outcome::Command(command) => {
            let source = looked.source.as_ref();
            let printable = source.is_some_and(|s| s.found.via == Via::Printable);
            // Arguments come from the remap when it replaces the command.
            let ran = source.map(|s| &s.effective().binding);
            let args = match ran {
                Some(Binding::Command(call)) => call.args.clone(),
                _ => None,
            };
            let prefix = source.and_then(Source::prefix_scale);
            Resolution::Command {
                command: *command,
                keys,
                text: printable.then(|| printable_text(input)).flatten(),
                shift_translated: source.is_some_and(|s| s.shift_translated),
                args,
                prefix,
                repeat: source.and_then(Source::repeat),
                local: source.is_some_and(Source::is_local),
                holder: source.map(|s| s.effective().map),
            }
        }
        Outcome::Prefix => Resolution::Prefix(keys),
        Outcome::Undefined => Resolution::Undefined(keys),
        Outcome::Unknown(name) => Resolution::Unknown {
            keys,
            name: Arc::clone(name),
        },
        Outcome::Aborted => Resolution::Aborted,
    }
}

fn unbound(keys: KeySeq) -> Lookup {
    Lookup {
        keys,
        outcome: Outcome::Undefined,
        prefix_map: None,
        source: None,
    }
}

/// An interrupted predicate drops the key. In an inactive map, [`Assumptions`] uses the same error
/// to let the search try both values of an unknown predicate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Aborted;

/// A layer's merged prefix maps in lookup order, each searched with its parents.
pub(crate) type Cursor = SmallVec<[KeymapId; 2]>;

type Cursors = SmallVec<[(usize, Cursor); 16]>;

pub(super) enum Hit<'e> {
    Binding(FoundRef<'e>),
    Prefix(Cursor, FoundRef<'e>),
    Hidden,
    Nothing,
}

enum Step<'e> {
    Binding(usize, FoundRef<'e>),
    /// All continuations, and the first binding for help about the prefix itself.
    Prefix(SmallVec<[(usize, Cursor); 4]>, FoundRef<'e>),
    Nothing,
}

impl BoundSlot {
    fn via(self) -> Via {
        match self {
            BoundSlot::Printable => Via::Printable,
            BoundSlot::Default => Via::Default,
            BoundSlot::Key(_) | BoundSlot::Remap(_) => Via::Key,
        }
    }
}

enum SlotHit<'e> {
    Found(FoundRef<'e>),
    Hidden,
    Nothing,
}

#[derive(Clone, Copy)]
pub(super) struct FoundRef<'e> {
    pub(super) binding: &'e Binding,
    map: KeymapId,
    pub(super) class: OwnerClass,
    unit: UnitId,
    pub(super) via: Via,
}

impl FoundRef<'_> {
    fn to_owned(self) -> Found {
        Found {
            binding: self.binding.clone(),
            map: self.map,
            class: self.class,
            unit: self.unit,
            via: self.via,
        }
    }
}

pub(crate) struct Resolver<'w, 'e> {
    ed: &'e Editor,
    at: Option<Where<'e>>,
    door: Option<Door<'w>>,
    /// Predicate choices while enumerating the possible bindings of an inactive map.
    assume: Option<&'w Assumptions<'w, 'e>>,
    opts: LookupOpts,
    layers: Layers,
}

/// Compute layers and their conditions once for all lookups in `f`.
pub(crate) fn with_view<R>(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    opts: LookupOpts,
    f: impl FnOnce(&Resolver<'_, '_>) -> R,
) -> Option<R> {
    let at = Where::of(rcx.editor(), view)?;
    let resolver = Resolver::new(&at, Some(Door { rcx, core }), opts).ok()?;
    Some(f(&resolver))
}

/// `Undefined` counts as bound. A parent's `Hide` masks only its branch.
pub(crate) fn binds(ed: &Editor, map: KeymapId, key: Key) -> bool {
    let found = Resolver::assuming(ed).in_map(map, BoundSlot::Key(key), &[key], false, 0);
    matches!(found, Ok(Hit::Binding(_) | Hit::Prefix(..)))
}

/// Without a buffer, assume every condition holds and skip fallbacks.
pub fn command_in_maps(ed: &Editor, maps: &[KeymapId], key: Key) -> Option<CommandId> {
    let resolver = Resolver {
        layers: maps
            .iter()
            .map(|&keymap| Layer {
                priority: 0,
                kind: LayerKind::Global,
                keymap,
            })
            .collect(),
        opts: LookupOpts {
            fallbacks: false,
            ..LookupOpts::default()
        },
        ..Resolver::assuming(ed)
    };
    match resolver.look(&[], &KeyOrText::Chord(key)).ok()?.outcome {
        Outcome::Command(command) => Some(command),
        _ => None,
    }
}

/// Treat `map` as the top layer even while help has suspended its menu.
pub fn lookup_over(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    map: KeymapId,
    keys: &[Key],
) -> Option<Source> {
    let (&last, pending) = keys.split_last()?;
    let at = Where::of(rcx.editor(), view)?;
    let mut resolver = Resolver::new(&at, Some(Door { rcx, core }), LookupOpts::default()).ok()?;
    let top = match resolver.layers.iter().position(|l| l.keymap == map) {
        Some(at) => resolver.layers.remove(at),
        None => Layer {
            priority: layer::priority::TRANSIENT,
            kind: LayerKind::Global,
            keymap: map,
        },
    };
    resolver.layers.insert(0, top);
    let source = resolver.raw_lookup(pending, last).ok()?.source?;
    (source.layer.keymap == map).then_some(source)
}

/// Return the binding and key index that block the lower layer. A prefix on the last
/// key blocks a command below it. Ignore `[t]` defaults.
pub(crate) fn shadowing(ed: &Editor, map: KeymapId, keys: &[Key]) -> Option<(Found, usize)> {
    let resolver = Resolver::assuming(ed);
    let mut maps = Cursor::from_slice(&[map]);
    for (i, &key) in keys.iter().enumerate() {
        match resolver
            .composed(&maps, BoundSlot::Key(key), &keys[..=i], false, 0)
            .ok()?
        {
            Hit::Binding(found) => return Some((found.to_owned(), i)),
            Hit::Prefix(_, found) if i + 1 == keys.len() => return Some((found.to_owned(), i)),
            Hit::Prefix(sub, _) => maps = sub,
            Hit::Hidden | Hit::Nothing => return None,
        }
    }
    None
}

pub(crate) fn has_default(ed: &Editor, map: KeymapId) -> bool {
    // Only an unconditional default can hide every lower terminal binding.
    !any_possible(ed, &[map], BoundSlot::Default, |hit| {
        !matches!(hit, Hit::Binding(_))
    })
}

impl<'w, 'e> Resolver<'w, 'e> {
    fn new(at: &Where<'e>, door: Option<Door<'w>>, opts: LookupOpts) -> Result<Self, Aborted> {
        let mut resolver = Resolver {
            ed: at.ed,
            at: Some(*at),
            door,
            assume: None,
            opts,
            layers: Layers::new(),
        };
        let mut layers = layer::active(at, None, &mut |p| resolver.holds(p, &[]).map_err(|Aborted| ()))
            .map_err(|()| Aborted)?;
        layers.retain(|l| match l.kind {
            LayerKind::Transient(_) => opts.transients,
            LayerKind::State(_) => opts.modal,
            _ => true,
        });
        resolver.layers = layers;
        Ok(resolver)
    }

    pub(crate) fn for_buffer(ed: &'e Editor, buffer: BufferId, opts: LookupOpts) -> Option<Self> {
        Self::new(&Where::of_buffer(ed, buffer)?, None, opts).ok()
    }

    pub(crate) fn for_view(
        ed: &'e Editor,
        view: ViewId,
        door: Option<(&'w ReadCx<'w>, &'w AsyncCx)>,
    ) -> Option<Self> {
        Self::new(
            &Where::of(ed, view)?,
            door.map(|(rcx, core)| Door { rcx, core }),
            LookupOpts::default(),
        )
        .ok()
    }

    /// An explicit documentation map describes that context even when read elsewhere. When
    /// the map already participates in dispatch, all the layers keep their actual priority.
    pub(crate) fn for_map(&self, map: KeymapId) -> Self {
        let active = self
            .layers
            .iter()
            .any(|l| walk(self.ed, &[l.keymap]).contains(&map));
        let layers = if active {
            self.layers.clone()
        } else if let Some(at) = self.at.as_ref()
            && self.ed.reg.layers.iter().any(|layer| layer.keymap == map)
        {
            // A layer can remap an action whose key belongs to the modal state beneath it.
            layer::active(at, Some(map), &mut |p| self.holds(p, &[]).map_err(|Aborted| ()))
                .unwrap_or_default()
        } else {
            let mut layers = Layers::new();
            // A prompt's local map reads without `global-override`, even when documented from a file.
            if !is_prompt_map(self.ed, map) {
                layers.extend(
                    self.layers
                        .iter()
                        .filter(|l| l.kind == LayerKind::Override)
                        .copied(),
                );
            }
            layers.extend(layer::initial_layers(self.ed, map));
            layers.push(Layer {
                keymap: map,
                kind: LayerKind::Local,
                priority: layer::priority::MAJOR,
            });
            layers.extend(
                self.layers
                    .iter()
                    .filter(|l| l.kind == LayerKind::Global)
                    .copied(),
            );
            layers
        };
        Self { layers, ..*self }
    }

    fn assuming(ed: &'e Editor) -> Self {
        Resolver {
            ed,
            at: None,
            door: None,
            assume: None,
            opts: LookupOpts::default(),
            layers: Layers::new(),
        }
    }

    fn ed(&self) -> &'e Editor {
        self.ed
    }

    pub(crate) fn layers(&self) -> &[Layer] {
        &self.layers
    }

    pub(crate) fn predicate_holds(&self, predicate: &Predicate) -> bool {
        self.holds(predicate, &[]).unwrap_or(false)
    }

    pub(crate) fn lookup(&self, keys: &[Key]) -> Lookup {
        let Some((&last, pending)) = keys.split_last() else {
            return unbound(KeySeq::Keys(SmallVec::new()));
        };
        self.raw_lookup(pending, last).unwrap_or_else(|Aborted| Lookup {
            keys: KeySeq::Keys(keys.iter().copied().collect()),
            outcome: Outcome::Aborted,
            prefix_map: None,
            source: None,
        })
    }

    /// Candidates for key hints. Some may resolve to nothing.
    pub(crate) fn next_keys(&self, prefix: &[Key]) -> Vec<Key> {
        let Ok(Some(cursors)) = self.cursors_after(prefix) else {
            return Vec::new();
        };
        let ed = self.ed();
        let mut next: Vec<Key> = Vec::new();
        for (_, maps) in &cursors {
            add_bound_keys(ed, maps, &mut next);
        }
        next.sort_unstable();
        next.dedup();
        next
    }

    /// Raw sequences can contain a fallback at any step. Dispatch has already
    /// translated its pending keys, so only the final key needs this treatment there.
    fn raw_lookup(&self, pending: &[Key], last: Key) -> Result<Lookup, Aborted> {
        let mut cursors = self.initial_cursors();
        let mut translated = SmallVec::<[Key; 4]>::new();
        for &key in pending {
            translated.push(key);
            let (Step::Prefix(maps, _), _) = self.chord_step(&cursors, key, &mut translated)? else {
                return Ok(unbound(keys(pending, Some(last))));
            };
            cursors = maps.into_iter().collect();
        }
        self.look_from(&cursors, &translated, &KeyOrText::Chord(last))
    }

    fn initial_cursors(&self) -> Cursors {
        self.layers
            .iter()
            .enumerate()
            .map(|(i, l)| (i, Cursor::from_slice(&[l.keymap])))
            .collect()
    }

    fn cursors_after(&self, pending: &[Key]) -> Result<Option<Cursors>, Aborted> {
        let mut cursors = self.initial_cursors();
        for (i, &key) in pending.iter().enumerate() {
            match self.step(&cursors, key, &pending[..=i])? {
                Step::Prefix(prefixes, _) => cursors = prefixes.into_iter().collect(),
                Step::Binding(..) | Step::Nothing => return Ok(None),
            }
        }
        Ok(Some(cursors))
    }

    fn look(&self, pending: &[Key], input: &KeyOrText) -> Result<Lookup, Aborted> {
        let Some(cursors) = self.cursors_after(pending)? else {
            // The editor changed under the pending prefix: it leads nowhere now.
            return Ok(unbound(keys(pending, input.key())));
        };
        self.look_from(&cursors, pending, input)
    }

    fn look_from(&self, cursors: &Cursors, pending: &[Key], input: &KeyOrText) -> Result<Lookup, Aborted> {
        let Some(key) = input.key() else {
            return self.printable_or_undefined(cursors, pending, keys(pending, None));
        };
        let mut so_far = SmallVec::<[Key; 4]>::from_slice(pending);
        so_far.push(key);
        let (step, shifted) = self.chord_step(cursors, key, &mut so_far)?;
        let (layer, found) = match step {
            Step::Binding(layer, found) => (layer, found),
            Step::Prefix(maps, found) => (maps[0].0, found),
            Step::Nothing => return Ok(unbound(keys(pending, Some(key)))),
        };
        self.finish(layer, found, so_far.last().copied(), shifted, &so_far)
    }

    /// Keep a winning fallback in `so_far` so the next key follows the translated prefix.
    fn chord_step(
        &self,
        cursors: &Cursors,
        key: Key,
        so_far: &mut [Key],
    ) -> Result<(Step<'e>, bool), Aborted> {
        let direct = self.step(cursors, key, so_far)?;
        if !matches!(direct, Step::Nothing) {
            return Ok((direct, false));
        }
        // Space produces the same text with Shift. Try its ordinary binding
        // before the printable slot, without turning movement into selection.
        if self.opts.fallbacks && key.is_shifted_space() {
            let space = Key::char(' ');
            if let Some(last) = so_far.last_mut() {
                *last = space;
            }
            return self.chord_step(cursors, space, so_far);
        }
        if key.is_printable()
            && let Some((layer, found)) = self.printable(cursors, so_far)?
        {
            return Ok((Step::Binding(layer, found), false));
        }
        if self.opts.fallbacks {
            let named = option_fallback(self.ed, key).map(|k| (k, false));
            for (fallback, shifted) in named.into_iter().chain(fallbacks(key)) {
                if let Some(last) = so_far.last_mut() {
                    *last = fallback;
                }
                let step = self.step(cursors, fallback, so_far)?;
                if !matches!(step, Step::Nothing) {
                    return Ok((step, shifted));
                }
            }
        }
        Ok((Step::Nothing, false))
    }

    fn step(&self, cursors: &[(usize, Cursor)], key: Key, keys: &[Key]) -> Result<Step<'e>, Aborted> {
        let mut prefixes: SmallVec<[(usize, Cursor); 4]> = SmallVec::new();
        let mut first = None;
        for (layer, maps) in cursors {
            let mut hit = self.composed(maps, BoundSlot::Key(key), keys, true, 0)?;
            // Merged prefixes do not carry the menu's default. Try it only
            // after checking every explicit continuation in this layer.
            let root = self.layers[*layer].keymap;
            if matches!(hit, Hit::Nothing) && crate::menu::engine::letter_after_prefix(self.ed, root, keys) {
                hit = self.composed(&[root], BoundSlot::Default, keys, false, 0)?;
            }
            match hit {
                Hit::Prefix(sub, found) => {
                    first.get_or_insert(found);
                    prefixes.push((*layer, sub));
                }
                Hit::Binding(found) if prefixes.is_empty() => return Ok(Step::Binding(*layer, found)),
                Hit::Binding(_) => break,
                Hit::Hidden | Hit::Nothing => {}
            }
        }
        Ok(if let Some(found) = first {
            Step::Prefix(prefixes, found)
        } else {
            Step::Nothing
        })
    }

    fn composed(
        &self,
        maps: &[KeymapId],
        which: BoundSlot,
        keys: &[Key],
        defaults: bool,
        depth: usize,
    ) -> Result<Hit<'e>, Aborted> {
        let mut prefixes = Cursor::new();
        let mut first = None;
        let mut hidden = false;
        for &map in maps {
            match self.in_map(map, which, keys, defaults, depth)? {
                Hit::Binding(found) if prefixes.is_empty() => return Ok(Hit::Binding(found)),
                Hit::Binding(_) => break,
                Hit::Prefix(sub, found) => {
                    first.get_or_insert(found);
                    prefixes.extend(sub);
                }
                Hit::Hidden => hidden = true,
                Hit::Nothing => {}
            }
        }
        Ok(if let Some(found) = first {
            Hit::Prefix(prefixes, found)
        } else if hidden {
            Hit::Hidden
        } else {
            Hit::Nothing
        })
    }

    /// `Hide` masks this map's parents and default, leaving later maps in play.
    fn in_map(
        &self,
        map: KeymapId,
        which: BoundSlot,
        keys: &[Key],
        defaults: bool,
        depth: usize,
    ) -> Result<Hit<'e>, Aborted> {
        let Some(km) = self.ed().reg.keymaps.get(map) else {
            return Ok(Hit::Nothing);
        };
        match self.slot(which.of(km), map, which.via(), keys)? {
            SlotHit::Hidden => Ok(Hit::Hidden),
            SlotHit::Found(found) => match (found.binding, which) {
                (Binding::Prefix(sub), BoundSlot::Key(_)) => {
                    let mut merged = Cursor::from_slice(&[*sub]);
                    // A parent's default blocks later parents' prefixes unless this map
                    // has a default of its own.
                    let own_default = defaults
                        && !matches!(
                            self.slot(Some(km.default_slot()), map, Via::Default, keys)?,
                            SlotHit::Nothing
                        );
                    let parent_defaults = defaults && !own_default;
                    if let Hit::Prefix(prefixes, _) = self.parents(km, which, keys, parent_defaults, depth)? {
                        merged.extend(prefixes);
                    }
                    Ok(Hit::Prefix(merged, found))
                }
                // A prefix map binds keys only: in a printable or remap slot it binds nothing.
                (Binding::Prefix(_), _) => self.unbound_in(km, map, which, keys, defaults, depth),
                _ => Ok(Hit::Binding(found)),
            },
            SlotHit::Nothing => self.unbound_in(km, map, which, keys, defaults, depth),
        }
    }

    /// Inherited explicit keys beat this map's `[t]`, which in turn suppresses inherited defaults.
    fn unbound_in(
        &self,
        km: &'e Keymap,
        map: KeymapId,
        which: BoundSlot,
        keys: &[Key],
        defaults: bool,
        depth: usize,
    ) -> Result<Hit<'e>, Aborted> {
        let default = match which {
            BoundSlot::Key(_) if defaults => self.slot(Some(km.default_slot()), map, Via::Default, keys)?,
            _ => SlotHit::Nothing,
        };
        let parent_defaults = defaults && matches!(default, SlotHit::Nothing);
        Ok(
            match (self.parents(km, which, keys, parent_defaults, depth)?, default) {
                // A prefix as a default leads nowhere: no key sequence names it.
                (Hit::Nothing, SlotHit::Found(found)) if !matches!(found.binding, Binding::Prefix(_)) => {
                    Hit::Binding(found)
                }
                (Hit::Nothing, SlotHit::Hidden) => Hit::Hidden,
                (inherited, _) => inherited,
            },
        )
    }

    fn parents(
        &self,
        km: &Keymap,
        which: BoundSlot,
        keys: &[Key],
        defaults: bool,
        depth: usize,
    ) -> Result<Hit<'e>, Aborted> {
        if depth >= MAX_PARENT_DEPTH || km.parents.is_empty() {
            return Ok(Hit::Nothing);
        }
        self.composed(&km.parents, which, keys, defaults, depth + 1)
    }

    fn slot(
        &self,
        slot: Option<&'e Slot>,
        map: KeymapId,
        via: Via,
        keys: &[Key],
    ) -> Result<SlotHit<'e>, Aborted> {
        let Some(slot) = slot else {
            return Ok(SlotHit::Nothing);
        };
        for (class, binding, unit) in slot.classes() {
            match self.unwrap(binding, keys)? {
                Some(Binding::Hide) => return Ok(SlotHit::Hidden),
                Some(binding) => {
                    return Ok(SlotHit::Found(FoundRef {
                        binding,
                        map,
                        class,
                        unit,
                        via,
                    }));
                }
                None => {}
            }
        }
        Ok(SlotHit::Nothing)
    }

    fn unwrap(&self, binding: &'e Binding, keys: &[Key]) -> Result<Option<&'e Binding>, Aborted> {
        match binding {
            Binding::When(inner, condition) => {
                let predicate = &condition.predicate;
                let holds = match self.assume {
                    Some(assume) => assume.holds(predicate)?,
                    None => self.holds(predicate, keys)?,
                };
                if holds {
                    self.unwrap(inner, keys)
                } else if let Some(next) = &condition.otherwise {
                    self.unwrap(next, keys)
                } else {
                    Ok(None)
                }
            }
            binding => Ok(Some(binding)),
        }
    }

    fn holds(&self, predicate: &Predicate, keys: &[Key]) -> Result<bool, Aborted> {
        let Some(at) = self.at.as_ref() else {
            return Ok(true);
        };
        match predicate {
            Predicate::Rust(f) => Ok(self.door.is_some_and(|door| f(door.rcx))),
            Predicate::Key(f) => Ok(f(&key_ctx(at, keys))),
            Predicate::Script(f) => self.script(at, f.as_ref(), keys),
            Predicate::Named(_, inner) => self.holds(inner, keys),
        }
    }

    fn script(&self, at: &Where<'_>, f: &dyn KeyScript, keys: &[Key]) -> Result<bool, Aborted> {
        let Some(door) = self.door else {
            return Ok(false);
        };
        match f.holds(door.core, &key_ctx(at, keys)) {
            Ok(holds) => Ok(holds),
            Err(ScriptError::Interrupted(_)) => Err(Aborted),
            Err(err) => {
                tracing::warn!(target: "ned_core", "key predicate at {}: {err}", f.origin());
                Ok(false)
            }
        }
    }

    fn script_holds(&self, f: &dyn KeyScript, keys: &[Key]) -> bool {
        self.at
            .as_ref()
            .is_some_and(|at| self.script(at, f, keys).unwrap_or(false))
    }

    fn printable(
        &self,
        cursors: &[(usize, Cursor)],
        keys: &[Key],
    ) -> Result<Option<(usize, FoundRef<'e>)>, Aborted> {
        for (layer, maps) in cursors {
            if let Hit::Binding(found) = self.composed(maps, BoundSlot::Printable, keys, false, 0)? {
                return Ok(Some((*layer, found)));
            }
        }
        Ok(None)
    }

    fn printable_or_undefined(
        &self,
        cursors: &[(usize, Cursor)],
        keys: &[Key],
        typed: KeySeq,
    ) -> Result<Lookup, Aborted> {
        match self.printable(cursors, keys)? {
            Some((layer, found)) => {
                let mut looked = self.finish(layer, found, None, false, keys)?;
                looked.keys = typed;
                Ok(looked)
            }
            None => Ok(unbound(typed)),
        }
    }

    /// Remap only once, even if the resulting command also has a remap.
    fn finish(
        &self,
        layer: usize,
        found: FoundRef<'e>,
        key: Option<Key>,
        shifted: bool,
        keys: &[Key],
    ) -> Result<Lookup, Aborted> {
        let mut remap = None;
        let outcome = match found.binding {
            Binding::Command(call) => match self.ed().reg.commands.id(&call.name) {
                Some(from) => match self.remap(from, keys)? {
                    Some((remap_layer, remapped)) => {
                        let outcome = self.outcome_of(remapped.binding);
                        remap = Some(Remapped {
                            from,
                            layer: self.layers[remap_layer],
                            found: remapped.to_owned(),
                        });
                        outcome
                    }
                    None => Outcome::Command(from),
                },
                None => Outcome::Unknown(Arc::clone(&call.name)),
            },
            binding => self.outcome_of(binding),
        };
        Ok(Lookup {
            keys: KeySeq::Keys(keys.iter().copied().collect()),
            outcome,
            prefix_map: match found.binding {
                Binding::Prefix(map) => Some(*map),
                _ => None,
            },
            source: Some(Source {
                layer: self.layers[layer],
                found: found.to_owned(),
                key,
                shift_translated: shifted,
                remap,
            }),
        })
    }

    fn outcome_of(&self, binding: &Binding) -> Outcome {
        match binding {
            Binding::Command(call) => match self.ed().reg.commands.id(&call.name) {
                Some(command) => Outcome::Command(command),
                None => Outcome::Unknown(Arc::clone(&call.name)),
            },
            Binding::Prefix(_) => Outcome::Prefix,
            Binding::Undefined | Binding::Hide | Binding::When(..) => Outcome::Undefined,
        }
    }

    fn remap(&self, from: CommandId, keys: &[Key]) -> Result<Option<(usize, FoundRef<'e>)>, Aborted> {
        for (i, l) in self.layers.iter().enumerate() {
            if let Hit::Binding(found) = self.composed(&[l.keymap], BoundSlot::Remap(from), keys, false, 0)? {
                return Ok(Some((i, found)));
            }
        }
        Ok(None)
    }

    /// `WhileInMap` counts explicit and printable bindings but ignores defaults.
    /// Text without a key can match only the printable slot.
    fn own_binding(&self, keymap: KeymapId, keys: &[Key], text: bool) -> Result<Option<Binding>, Aborted> {
        let (pending, last) = if text {
            (keys, None)
        } else {
            let Some((&last, pending)) = keys.split_last() else {
                return Ok(None);
            };
            (pending, Some(last))
        };
        let mut maps = Cursor::from_slice(&[keymap]);
        for (i, &key) in pending.iter().enumerate() {
            match self.composed(&maps, BoundSlot::Key(key), &keys[..=i], false, 0)? {
                Hit::Prefix(sub, _) => maps = sub,
                _ => return Ok(None),
            }
        }
        if let Some(last) = last {
            match self.composed(&maps, BoundSlot::Key(last), keys, false, 0)? {
                Hit::Binding(found) => return Ok(Some(found.binding.clone())),
                Hit::Prefix(..) | Hit::Hidden => return Ok(None),
                Hit::Nothing => {}
            }
            if !last.is_printable() {
                return Ok(None);
            }
        }
        Ok(self
            .printable(&[(0, maps)], keys)?
            .map(|(_, found)| found.binding.clone()))
    }
}

pub(super) fn is_prompt_map(ed: &Editor, map: KeymapId) -> bool {
    let chain = walk(ed, &[map]);
    [
        crate::prompt::PROMPT_MAP,
        crate::prompt::YES_NO_MAP,
        crate::prompt::keys::KEY_MAP,
    ]
    .into_iter()
    .filter_map(|name| ed.reg.keymaps.id(name))
    .any(|id| chain.contains(&id))
}

struct Assumptions<'a, 'e> {
    choices: &'a [(&'e Predicate, bool)],
    unknown: Cell<Option<&'e Predicate>>,
}

impl<'e> Assumptions<'_, 'e> {
    fn holds(&self, predicate: &'e Predicate) -> Result<bool, Aborted> {
        if let Some((_, holds)) = self.choices.iter().find(|(p, _)| p.same(predicate)) {
            return Ok(*holds);
        }
        self.unknown.set(Some(predicate));
        Err(Aborted)
    }
}

/// Branch only on predicates the lookup consults, without running user code in an unrelated buffer.
pub(super) fn possible<'e>(
    ed: &'e Editor,
    maps: &[KeymapId],
    which: BoundSlot,
    visit: &mut impl FnMut(Hit<'e>),
) {
    any_possible(ed, maps, which, |hit| {
        visit(hit);
        false
    });
}

pub(super) fn any_possible<'e>(
    ed: &'e Editor,
    maps: &[KeymapId],
    which: BoundSlot,
    mut accepts: impl FnMut(Hit<'e>) -> bool,
) -> bool {
    fn branch<'e>(
        ed: &'e Editor,
        maps: &[KeymapId],
        which: BoundSlot,
        choices: &mut SmallVec<[(&'e Predicate, bool); 4]>,
        accepts: &mut impl FnMut(Hit<'e>) -> bool,
    ) -> bool {
        let assume = Assumptions {
            choices,
            unknown: Cell::new(None),
        };
        let resolver = Resolver {
            assume: Some(&assume),
            ..Resolver::assuming(ed)
        };
        if let Ok(hit) = resolver.composed(maps, which, &[], true, 0) {
            return accepts(hit);
        } else if let Some(predicate) = assume.unknown.get() {
            for value in [true, false] {
                choices.push((predicate, value));
                let accepted = branch(ed, maps, which, choices, accepts);
                choices.pop();
                if accepted {
                    return true;
                }
            }
        }
        false
    }
    branch(ed, maps, which, &mut SmallVec::new(), &mut accepts)
}

fn key_ctx<'k>(at: &Where<'k>, keys: &'k [Key]) -> KeyCtx<'k> {
    KeyCtx {
        ed: at.ed,
        view: at.view,
        buffer: at.buffer_id(),
        keys,
    }
}

pub(super) fn bound_keys(ed: &Editor, maps: &[KeymapId]) -> Vec<Key> {
    let mut keys = Vec::new();
    add_bound_keys(ed, maps, &mut keys);
    keys.sort_unstable();
    keys.dedup();
    keys
}

fn add_bound_keys(ed: &Editor, maps: &[KeymapId], keys: &mut Vec<Key>) {
    for map in walk(ed, maps) {
        if let Some(km) = ed.reg.keymaps.get(map) {
            keys.extend(km.bindings().map(|(&key, _)| key));
        }
    }
}

pub(crate) fn walk(ed: &Editor, maps: &[KeymapId]) -> SmallVec<[KeymapId; 8]> {
    let mut out: SmallVec<[KeymapId; 8]> = SmallVec::new();
    let mut todo: SmallVec<[(KeymapId, usize); 8]> = maps.iter().rev().map(|&m| (m, 0)).collect();
    while let Some((map, depth)) = todo.pop() {
        out.push(map);
        if depth < MAX_PARENT_DEPTH
            && let Some(km) = ed.reg.keymaps.get(map)
        {
            todo.extend(km.parents.iter().rev().map(|&p| (p, depth + 1)));
        }
    }
    out
}

fn keys(pending: &[Key], last: Option<Key>) -> KeySeq {
    let mut keys: SmallVec<[Key; 4]> = SmallVec::from_slice(pending);
    keys.extend(last);
    KeySeq::Keys(keys)
}

/// The flag marks Shift translation, including lowercasing, so a motion can extend the selection.
fn fallbacks(key: Key) -> SmallVec<[(Key, bool); 3]> {
    let mut out = SmallVec::new();
    out.extend(named_fallback(key).map(|k| (k, false)));
    if key.is_printable() {
        return out;
    }
    if key.mods().contains(Mods::SHIFT) {
        let unshifted = Key::new(key.code(), key.mods() - Mods::SHIFT);
        out.push((unshifted, true));
        out.extend(named_fallback(unshifted).map(|k| (k, true)));
    } else if let Some(lower) = downcased(key) {
        out.push((lower, true));
    }
    out
}

/// Modified uppercase ASCII letters arrive with Shift (`M-S-a`).
fn downcased(key: Key) -> Option<Key> {
    let KeyCode::Char(c) = key.code() else {
        return None;
    };
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) if l != c => Some(Key::new(KeyCode::Char(l), key.mods())),
        _ => None,
    }
}

/// `C-m`, `C-i` and `C-[` fall back only when configured.
fn named_fallback(key: Key) -> Option<Key> {
    let code = match key.code() {
        KeyCode::Fn(FnKey::Backspace) => KeyCode::Char('\x7f'),
        KeyCode::Fn(FnKey::Delete) => KeyCode::Fn(FnKey::DeleteChar),
        _ => return None,
    };
    Some(Key::new(code, key.mods()))
}

fn undefined(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let report = ed
        .ext
        .get_mut::<Engine>()
        .and_then(|e| e.transients.take_report());
    match report {
        Some(Unresolved::Quit) => return Err(CmdError::Quit),
        Some(Unresolved::NotDefined(name)) => ed.message(format!("{name} is not defined")),
        Some(Unresolved::Undefined(said)) => ed.message(said),
        None => ed.message(undefined_text(&inv.keys, in_secret(ed, inv))),
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(
        CommandDef::at(
            StaticPlace::Internal,
            UNDEFINED_COMMAND,
            "Report that the key sequence just typed runs nothing.",
            Handler::Sync(undefined),
        )
        .with_flags(
            CmdFlags::NO_REPEAT | CmdFlags::NO_HISTORY | CmdFlags::KEEP_GOAL | CmdFlags::KEEP_SELECTION,
        ),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_display::parse_keys;
    use ned_text::{Selection, SpanKeys, SpanPatch, SpanProps};

    use super::*;
    use crate::keymap::printable::SELF_INSERT;
    use crate::keymap::testing::Fixture;

    const BASE: OwnerClass = OwnerClass::Base;

    #[test]
    fn keys_fall_back_to_their_ascii_form_then_drop_shift() {
        let named = |keys: &str| parse_keys(keys).expect("a key").keys()[0];
        let shifted = |code| Key::new(code, Mods::SHIFT);
        let meta = |c| Key::new(KeyCode::Char(c), Mods::ALT);
        let cases: [(Key, &[&str]); 16] = [
            (Key::fn_key(FnKey::Backspace), &["DEL"]),
            (named("C-m"), &[]),
            (named("C-i"), &[]),
            (named("C-["), &[]),
            (named("RET"), &[]),
            (named("TAB"), &[]),
            (named("ESC"), &[]),
            (shifted(KeyCode::Fn(FnKey::Up)), &["<up> (shift dropped)"]),
            (
                shifted(KeyCode::Fn(FnKey::Backspace)),
                &["S-DEL", "<backspace> (shift dropped)", "DEL (shift dropped)"],
            ),
            (shifted(KeyCode::Char('\r')), &["RET (shift dropped)"]),
            (Key::char('a'), &[]),
            (Key::char('K'), &[]),
            (shifted(KeyCode::Char('a')), &[]),
            (meta('Ä'), &["M-ä (shift dropped)"]),
            (meta('ä'), &[]),
            (Key::char('Ä'), &[]),
        ];
        for (key, expected) in cases {
            let tried: Vec<String> = fallbacks(key)
                .iter()
                .map(|(k, dropped)| format!("{k}{}", if *dropped { " (shift dropped)" } else { "" }))
                .collect();
            assert_eq!(tried, expected, "{key}");
        }
    }

    #[test]
    fn a_higher_layers_default_beats_lower_keys_and_a_maps_own_keys_beat_its_default() {
        let mut f = Fixture::new();
        f.commands(&["t.default", "t.global", "t.parent"]);
        f.enter("normal");
        f.bind(BASE, "normal", "[t]", Binding::command("t.default"));
        f.key("global", "a", "t.global");
        assert_eq!(f.resolve("a"), "t.default", "the minor-mode [t] beats global a");
        assert_eq!(
            f.resolve("C-x"),
            "t.default",
            "a default takes prefix keys of lower layers too"
        );
        let parent = f.reg(BASE).keymap("parent");
        f.key("parent", "b", "t.parent");
        let normal = f.ed.reg.keymaps.id("normal").expect("the state's map");
        f.ed.reg
            .keymaps
            .get_mut(normal)
            .expect("a map")
            .parents
            .push(parent);
        assert_eq!(
            f.resolve("b"),
            "t.parent",
            "a parent's specific key beats the child's [t]"
        );
    }

    fn parents_of_major(f: &mut Fixture, names: &[&str]) {
        let ids: Vec<KeymapId> = names.iter().map(|n| f.reg(BASE).keymap(n)).collect();
        let major = f.ed.reg.keymaps.id("plain").expect("the major map");
        f.ed.reg.keymaps.get_mut(major).expect("a map").parents = ids.into_iter().collect();
    }

    #[test]
    fn a_fallback_can_start_a_longer_binding() {
        let t = crate::server::tests::TestCore::new();
        let (view, command) = t.update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("fallback");
            let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
            let command = ed.reg.commands.id("prefix.universal").unwrap();
            Registrar::new(ed, unit, OwnerClass::User)
                .bind("global", "<f5> x", Binding::command("prefix.universal"))
                .unwrap();
            (view, command)
        });
        t.core
            .read(|r| {
                let typed = parse_keys("S-<f5> x").unwrap();
                let [first, last] = typed.keys() else {
                    unreachable!()
                };
                let start = resolve(r, &t.core, view, &[], &KeyOrText::Chord(*first));
                let Resolution::Prefix(prefix) = start else {
                    panic!("fallback needs a prefix")
                };
                let next = resolve(r, &t.core, view, prefix.keys(), &KeyOrText::Chord(*last));
                assert!(matches!(next, Resolution::Command { command: id, .. } if id == command));
                let found = lookup(r, &t.core, view, typed.keys(), LookupOpts::default());
                assert_eq!(found.outcome, Outcome::Command(command));
                assert_eq!(found.keys, parse_keys("<f5> x").unwrap());
            })
            .unwrap();
    }

    #[test]
    fn prefix_maps_of_a_map_and_its_parents_merge_past_a_shadowed_binding() {
        let mut f = Fixture::new();
        f.commands(&["t.x", "t.y", "t.shadowed"]);
        parents_of_major(&mut f, &["p1", "p2"]);
        let grand = f.reg(BASE).keymap("grand");
        let p1 = f.ed.reg.keymaps.id("p1").expect("p1");
        f.ed.reg.keymaps.get_mut(p1).expect("a map").parents.push(grand);
        f.key("p1", "C-c x", "t.x");
        f.key("grand", "C-c", "t.shadowed");
        f.key("p2", "C-c y", "t.y");
        assert_eq!(f.resolve("C-c x"), "t.x");
        assert_eq!(
            f.resolve("C-c y"),
            "t.y",
            "p1's prefix shadows grand's command, not p2's prefix"
        );
    }

    #[test]
    fn a_command_between_merged_prefixes_shadows_the_prefixes_after_it() {
        let mut f = Fixture::new();
        f.commands(&["t.x", "t.y", "t.command"]);
        parents_of_major(&mut f, &["p1", "p2", "p3"]);
        f.key("p1", "C-c x", "t.x");
        f.key("p2", "C-c", "t.command");
        f.key("p3", "C-c y", "t.y");
        assert_eq!(f.resolve("C-c x"), "t.x");
        assert_eq!(
            f.resolve("C-c y"),
            "undefined",
            "p2's command ends the composed lookup"
        );
    }

    #[test]
    fn normal_state_leaves_unbound_letters_undefined_while_a_modes_own_key_stays() {
        let mut f = Fixture::new();
        f.commands(&[SELF_INSERT, "t.quit", "t.next"]);
        // The global printable slot is bound in `keys/core.lua`, which this fixture does not load.
        f.key("global", "[printable]", SELF_INSERT);
        f.enter("normal");
        f.bind(
            BASE,
            "normal",
            &format!("<remap> <{SELF_INSERT}>"),
            Binding::Undefined,
        );
        f.key("normal", "a", "t.next");
        f.key("plain", "q", "t.quit");
        assert_eq!(
            f.resolve("K"),
            "undefined",
            "unbound upper case is undefined in normal"
        );
        assert_eq!(f.resolve("z"), "undefined");
        assert_eq!(
            f.resolve("q"),
            "t.quit",
            "help's q: a direct binding is not remapped"
        );
        assert_eq!(f.resolve("a"), "t.next");
        f.enter("insert");
        assert_eq!(f.resolve("K"), SELF_INSERT);
    }

    #[test]
    fn the_modal_state_beats_the_span_keymap_at_the_head_and_a_local_map_replaces_the_major() {
        let mut f = Fixture::new();
        f.commands(&["t.apply", "t.next", "t.major", "t.local", "t.stage"]);
        let buffer = f.show_text("section one\nbody\n");
        f.enter("special");
        f.key("special", "a", "t.next");
        f.key("plain", "s", "t.major");
        f.key("plain", "x", "t.major");
        let section = f.reg(BASE).keymap("foldable-sections");
        let local = f.reg(BASE).keymap("local");
        f.key("foldable-sections", "a", "t.apply");
        f.key("foldable-sections", "x", "t.stage");
        f.key("local", "s", "t.local");
        let patch = SpanPatch {
            keys: SpanKeys::KEYMAP | SpanKeys::LOCAL_MAP,
            props: SpanProps {
                keymap: Some(section),
                local_map: Some(local),
                ..SpanProps::default()
            },
        };
        let b = f.ed.buffers.get_mut(buffer).expect("the buffer");
        b.derived().spans.set(0..11, &patch);
        assert_eq!(
            f.resolve("a"),
            "t.next",
            "S14: a key the state binds does the same on the section"
        );
        assert_eq!(
            f.resolve("x"),
            "t.stage",
            "foldable-sections has the keys the state leaves free"
        );
        assert_eq!(f.resolve("s"), "t.local");
        let view = f.view();
        f.ed.views[view].sels.set(0, Selection::at(13));
        assert_eq!(f.resolve("a"), "t.next");
        assert_eq!(f.resolve("x"), "t.major");
        assert_eq!(f.resolve("s"), "t.major");
    }
}
