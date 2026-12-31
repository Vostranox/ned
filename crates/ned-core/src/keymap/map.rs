// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keymaps. A slot keeps one binding per owner class (`Base < Scheme < Package < User`).
//! A lookup takes the highest class whose binding applies. A failed condition tries the next choice
//! or class. `Hide` (`false` in Lua) hides the lower classes and the map's parents.
//! Parent changes and rollback must invalidate terminal routing via `Editor::bindings_changed`.

use std::cell::Cell;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{CommandId, KeymapId, UnitId, ViewId};
use ned_display::{FnKey, Key, KeyParseError, KeySeq, parse_keys};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::repeat::Repeat;
use super::resolve::KeyCtx;
use crate::command::invocation::Prefix;
use crate::cx::{AsyncCx, Cx, ReadCx};
use crate::editor::Editor;
use crate::registry::{OwnerClass, RegisterError, Registrar};
use crate::value::{ScriptError, SourceLoc, Value};

/// Limit lookup if a cycle bypasses `define`, which checks all ancestors regardless of depth.
pub(crate) const MAX_PARENT_DEPTH: usize = 16;

/// A command bound by name; resolved lazily, so an unknown name reports `<cmd> is not defined`.
#[derive(Clone, Debug, PartialEq)]
pub struct CommandCall {
    pub name: Arc<str>,
    /// `None` lets the command resolve its arguments as usual.
    pub args: Option<Arc<[Value]>>,
    pub prefix: Option<PrefixScale>,
    /// `None` leaves repeating to the command's group.
    pub repeat: Option<Repeat>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrefixScale {
    /// A factor of 1 preserves even a nonnumeric prefix.
    Times(i64),
    Universal,
}

impl PrefixScale {
    pub fn apply(self, typed: Prefix) -> Prefix {
        match (self, typed) {
            (PrefixScale::Times(1), typed) => typed,
            (PrefixScale::Times(n), typed) => Prefix::Number(typed.numeric().saturating_mul(n)),
            (PrefixScale::Universal, Prefix::None) => Prefix::Universal(1),
            (PrefixScale::Universal, Prefix::Universal(n)) => Prefix::Universal(n.saturating_add(1)),
            (PrefixScale::Universal, typed) => Prefix::Number(typed.numeric().saturating_mul(4)),
        }
    }
}

/// False or an error falls through, but interrupting a script aborts the key.
/// Inside `update`, key lookup can evaluate only `Key` predicates.
#[derive(Clone)]
pub enum Predicate {
    Rust(fn(&ReadCx<'_>) -> bool),
    Key(fn(&KeyCtx<'_>) -> bool),
    Script(Rc<dyn KeyScript>),
    /// Keep the name so the binding reads back as written.
    Named(Arc<str>, Box<Predicate>),
}

impl Predicate {
    pub fn name(&self) -> Option<&str> {
        match self {
            Predicate::Named(name, _) => Some(name),
            _ => None,
        }
    }
}

/// Pass `KeyCtx` directly so only fields the script reads need conversion to Lua.
pub trait KeyScript {
    /// Runs under `AsyncCx::read`, so scripts can only read.
    fn holds(&self, core: &AsyncCx, ctx: &KeyCtx<'_>) -> Result<bool, ScriptError>;

    fn origin(&self) -> SourceLoc;
}

impl fmt::Debug for Predicate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Predicate::Rust(_) => f.write_str("Predicate::Rust"),
            Predicate::Key(_) => f.write_str("Predicate::Key"),
            Predicate::Script(script) => write!(f, "Predicate::Script({})", script.origin()),
            Predicate::Named(name, _) => write!(f, "Predicate::Named({name})"),
        }
    }
}

/// A saved override can include the binding that applied when its condition failed.
#[derive(Clone, Debug)]
pub struct Condition {
    pub predicate: Predicate,
    pub otherwise: Option<Box<Binding>>,
}

#[derive(Clone, Debug)]
pub enum Binding {
    Command(CommandCall),
    Prefix(KeymapId),
    /// Shadows the parents and lower owner classes only (`false`): the layers below still apply.
    Hide,
    /// Stops the lookup: "KEY is undefined".
    Undefined,
    When(Box<Binding>, Condition),
}

impl Binding {
    pub fn command(name: &str) -> Binding {
        Binding::Command(CommandCall {
            name: Arc::from(name),
            args: None,
            prefix: None,
            repeat: None,
        })
    }

    pub fn command_with(name: &str, args: impl Into<Arc<[Value]>>) -> Binding {
        Binding::Command(CommandCall {
            name: Arc::from(name),
            args: Some(args.into()),
            prefix: None,
            repeat: None,
        })
    }

    pub fn when(binding: Binding, predicate: Predicate) -> Binding {
        Binding::When(
            Box::new(binding),
            Condition {
                predicate,
                otherwise: None,
            },
        )
    }

    fn choices(&self) -> impl Iterator<Item = &Binding> {
        std::iter::successors(Some(self), |&b| match b {
            Binding::When(_, condition) => condition.otherwise.as_deref(),
            _ => None,
        })
    }

    fn prefixes(&self) -> impl Iterator<Item = KeymapId> {
        self.choices().filter_map(|mut b| {
            while let Binding::When(inner, _) = b {
                b = inner;
            }
            if let Binding::Prefix(id) = b {
                Some(*id)
            } else {
                None
            }
        })
    }

    /// `WhileInMap` compares commands by name alone, ignoring arguments and repeat rules.
    pub(crate) fn same(&self, other: &Binding) -> bool {
        match (self, other) {
            (Binding::Command(a), Binding::Command(b)) => a.name == b.name,
            (Binding::Prefix(a), Binding::Prefix(b)) => a == b,
            (Binding::Undefined, Binding::Undefined) | (Binding::Hide, Binding::Hide) => true,
            (Binding::When(a, p), Binding::When(b, q)) => {
                a.same(b)
                    && p.predicate.same(&q.predicate)
                    && match (&p.otherwise, &q.otherwise) {
                        (Some(a), Some(b)) => a.same(b),
                        (None, None) => true,
                        _ => false,
                    }
            }
            _ => false,
        }
    }
}

impl Predicate {
    pub(super) fn same(&self, other: &Predicate) -> bool {
        match (self, other) {
            (Predicate::Rust(f), Predicate::Rust(g)) => std::ptr::fn_addr_eq(*f, *g),
            (Predicate::Key(f), Predicate::Key(g)) => std::ptr::fn_addr_eq(*f, *g),
            (Predicate::Script(f), Predicate::Script(g)) => Rc::ptr_eq(f, g),
            (Predicate::Named(a, p), Predicate::Named(b, q)) => a == b && p.same(q),
            _ => false,
        }
    }
}

/// One binding per owner class, highest first.
#[derive(Clone, Debug, Default)]
pub struct Slot(SmallVec<[(OwnerClass, (Binding, UnitId)); 1]>);

impl Slot {
    pub fn effective(&self) -> Option<&(Binding, UnitId)> {
        self.0.first().map(|(_, entry)| entry)
    }

    /// Returns the previous binding in this class.
    pub fn set(&mut self, class: OwnerClass, b: Option<(Binding, UnitId)>) -> Option<(Binding, UnitId)> {
        let i = self.0.partition_point(|(owner, _)| *owner > class);
        if self.0.get(i).is_some_and(|(owner, _)| *owner == class) {
            return Some(match b {
                Some(entry) => std::mem::replace(&mut self.0[i].1, entry),
                None => self.0.remove(i).1,
            });
        }
        if let Some(entry) = b {
            self.0.insert(i, (class, entry));
        }
        None
    }

    pub fn get(&self, class: OwnerClass) -> Option<&(Binding, UnitId)> {
        self.0
            .iter()
            .find(|(owner, _)| *owner == class)
            .map(|(_, entry)| entry)
    }

    pub fn held_by(&self, class: OwnerClass, unit: UnitId) -> bool {
        self.get(class).is_some_and(|(_, owner)| *owner == unit)
    }

    pub fn classes(&self) -> impl Iterator<Item = (OwnerClass, &Binding, UnitId)> {
        self.0.iter().map(|(class, (b, unit))| (*class, b, *unit))
    }

    /// Each owner's alternatives in lookup order, before the next lower class.
    pub fn choices(&self) -> impl Iterator<Item = (OwnerClass, &Binding, UnitId)> {
        self.classes()
            .flat_map(|(class, binding, unit)| binding.choices().map(move |b| (class, b, unit)))
    }

    /// Bindings that can apply in this slot, including fallbacks beneath a conditional binding.
    pub(super) fn applicable(&self) -> impl Iterator<Item = (OwnerClass, &Binding)> {
        self.choices().scan(true, |open, (class, binding, _)| {
            let reachable = *open;
            *open = matches!(binding, Binding::When(..));
            reachable.then_some((class, binding))
        })
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct Keymap {
    pub id: KeymapId,
    pub name: Arc<str>,
    pub doc: Arc<str>,
    /// Created for intermediate keys of a sequence and omitted from named map listings.
    pub implicit_prefix: bool,
    /// A removed definition may still be active in buffers. Only its kind may reuse this map.
    pub(crate) retired: Option<super::places::Holder>,
    /// Units that give this map a use, independently of binding keys in it.
    pub(crate) declared_by: SmallVec<[UnitId; 1]>,
    /// Search parents in order. A parent's `Hide` masks only its branch,
    /// but its `[t]` can shadow later parents.
    pub parents: SmallVec<[KeymapId; 2]>,
    bindings: FxHashMap<Key, Slot>,
    default: Slot,
    printable: Slot,
    remaps: FxHashMap<CommandId, Slot>,
}

impl Keymap {
    pub fn new(id: KeymapId, name: Arc<str>, doc: Arc<str>) -> Self {
        Self {
            id,
            name,
            doc,
            implicit_prefix: false,
            retired: None,
            declared_by: SmallVec::new(),
            parents: SmallVec::new(),
            bindings: FxHashMap::default(),
            default: Slot::default(),
            printable: Slot::default(),
            remaps: FxHashMap::default(),
        }
    }

    /// The effective binding of `key` in this map alone (parents are the resolver's business).
    pub fn lookup(&self, key: Key) -> Option<&Binding> {
        self.bindings.get(&key).and_then(Slot::effective).map(|(b, _)| b)
    }

    pub fn set(
        &mut self,
        key: Key,
        class: OwnerClass,
        b: Option<(Binding, UnitId)>,
    ) -> Option<(Binding, UnitId)> {
        let slot = self.bindings.entry(key).or_default();
        let old = slot.set(class, b);
        if slot.is_empty() {
            self.bindings.remove(&key);
        }
        old
    }

    pub fn printable(&self) -> Option<&Binding> {
        self.printable.effective().map(|(b, _)| b)
    }

    pub fn set_printable(
        &mut self,
        class: OwnerClass,
        b: Option<(Binding, UnitId)>,
    ) -> Option<(Binding, UnitId)> {
        self.printable.set(class, b)
    }

    pub fn set_default(
        &mut self,
        class: OwnerClass,
        b: Option<(Binding, UnitId)>,
    ) -> Option<(Binding, UnitId)> {
        self.default.set(class, b)
    }

    pub fn remap(&self, c: CommandId) -> Option<&Binding> {
        self.remaps.get(&c).and_then(Slot::effective).map(|(b, _)| b)
    }

    pub fn set_remap(
        &mut self,
        c: CommandId,
        class: OwnerClass,
        b: Option<(Binding, UnitId)>,
    ) -> Option<(Binding, UnitId)> {
        let slot = self.remaps.entry(c).or_default();
        let old = slot.set(class, b);
        if slot.is_empty() {
            self.remaps.remove(&c);
        }
        old
    }

    pub fn bindings(&self) -> impl Iterator<Item = (&Key, &Slot)> {
        self.bindings.iter()
    }

    pub fn remaps(&self) -> impl Iterator<Item = (&CommandId, &Slot)> {
        self.remaps.iter()
    }

    pub fn slot(&self, key: Key) -> Option<&Slot> {
        self.bindings.get(&key)
    }

    pub fn printable_slot(&self) -> &Slot {
        &self.printable
    }

    pub fn default_slot(&self) -> &Slot {
        &self.default
    }

    pub fn remap_slot(&self, c: CommandId) -> Option<&Slot> {
        self.remaps.get(&c)
    }

    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
            && self.default.is_empty()
            && self.printable.is_empty()
            && self.remaps.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SlotKey {
    /// A key sequence or a remap.
    Keys(KeySeq),
    Default,
    Printable,
}

impl SlotKey {
    pub fn parse(s: &str) -> Result<SlotKey, KeyParseError> {
        match s.trim() {
            "[t]" => Ok(SlotKey::Default),
            "[printable]" => Ok(SlotKey::Printable),
            keys => parse_keys(keys).map(SlotKey::Keys),
        }
    }

    /// In configuration each word must name one chord. Input and menu switches such as
    /// `-u` still use the compact notation accepted by `parse_keys`.
    pub fn parse_binding(s: &str) -> Result<SlotKey, RegisterError> {
        let slot = Self::parse(s)?;
        if let Self::Keys(KeySeq::Keys(keys)) = &slot
            && keys.len() > 1
            && keys.len() != s.split_whitespace().count()
        {
            for word in s.split_whitespace() {
                let seq = parse_keys(word)?;
                if seq.keys().len() > 1 {
                    return Err(word_error(word, &seq));
                }
            }
        }
        Ok(slot)
    }
}

fn suggested_key(word: &str) -> Option<String> {
    let lower = word.to_ascii_lowercase();
    if let Some(key) = FnKey::from_name(&lower) {
        return Some(format!("<{key}>"));
    }
    match lower.as_str() {
        "enter" | "return" | "ret" => Some("RET".to_owned()),
        "space" | "spc" => Some("SPC".to_owned()),
        "escape" | "esc" => Some("ESC".to_owned()),
        "tab" | "del" | "lfd" | "nul" => Some(word.to_ascii_uppercase()),
        _ => {
            let (modifier, key) = lower.split_once('-')?;
            let prefix = match modifier {
                "ctrl" | "control" => "C",
                "alt" | "meta" => "M",
                "shift" => "S",
                "super" => "s",
                _ => return None,
            };
            (key.chars().count() == 1).then(|| format!("{prefix}-{key}"))
        }
    }
}

fn word_error(word: &str, seq: &KeySeq) -> RegisterError {
    let hint = suggested_key(word).map_or_else(String::new, |key| format!("{key:?}, or "));
    let meaning = match seq.keys() {
        [first, second] => format!("{first} and then {second}"),
        _ => "separate keys".to_owned(),
    };
    let separate = seq.to_string();
    RegisterError::Invalid(format!("{word:?} is not a key: write {hint}{separate:?} for {meaning}").into())
}

impl fmt::Display for SlotKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SlotKey::Keys(keys) => write!(f, "{keys}"),
            SlotKey::Default => f.write_str("[t]"),
            SlotKey::Printable => f.write_str("[printable]"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundSlot {
    Key(Key),
    Remap(CommandId),
    Default,
    Printable,
}

impl BoundSlot {
    /// The slot `self` names in `km`. The default and printable slots exist even when empty.
    pub(super) fn of(self, km: &Keymap) -> Option<&Slot> {
        match self {
            BoundSlot::Key(key) => km.slot(key),
            BoundSlot::Remap(command) => km.remap_slot(command),
            BoundSlot::Default => Some(km.default_slot()),
            BoundSlot::Printable => Some(km.printable_slot()),
        }
    }

    pub(super) fn put(
        self,
        km: &mut Keymap,
        class: OwnerClass,
        binding: Option<(Binding, UnitId)>,
    ) -> Option<(Binding, UnitId)> {
        match self {
            BoundSlot::Key(key) => km.set(key, class, binding),
            BoundSlot::Remap(command) => km.set_remap(command, class, binding),
            BoundSlot::Default => km.set_default(class, binding),
            BoundSlot::Printable => km.set_printable(class, binding),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Bound {
    map: KeymapId,
    slot: BoundSlot,
    class: OwnerClass,
    unit: UnitId,
    binding: Binding,
    layer: u64,
    /// Implicit prefix bindings kept alive by this sequence, shared with its rollback.
    path: Option<Rc<PrefixPath>>,
}

impl Bound {
    /// The map that holds the binding: for a key sequence, the prefix map of its last key.
    pub fn map(&self) -> KeymapId {
        self.map
    }

    pub fn slot(&self) -> BoundSlot {
        self.slot
    }

    pub fn class(&self) -> OwnerClass {
        self.class
    }

    /// Within a class, a later registration covers an earlier one on the same key.
    pub(crate) fn precedence(&self) -> (OwnerClass, u64) {
        (self.class, self.layer)
    }

    pub fn unit(&self) -> UnitId {
        self.unit
    }

    pub(super) fn note(&self, ed: &mut Editor, origin: super::source::Noted) {
        let Some(layers) = ed.ext.get_mut::<BindingLayers>() else {
            return;
        };
        if let Some(layer) = layers
            .slots
            .get_mut(&(self.map, self.slot, self.class))
            .and_then(|stack| stack.iter_mut().find(|layer| layer.id == self.layer))
        {
            layer.origin = Some(origin);
        } else if let Some(row) = layers
            .waiting
            .iter_mut()
            .find(|row| row.bound.layer == self.layer)
        {
            row.origin = Some(origin);
        }
    }

    /// Each implicit prefix slot and whether this binding first claimed it for its load unit.
    pub(super) fn prefix_slots(&self) -> impl Iterator<Item = (KeymapId, Key, bool)> {
        self.path.iter().flat_map(|path| {
            path.steps.iter().map(|step| {
                let (map, key, _) = step.edge;
                (map, key, step.first_for_unit)
            })
        })
    }
}

/// The handle and the unit rollback remove the same layer. Two registrations from one unit
/// may even bind the same command, so the binding itself cannot identify a layer.
#[derive(Default)]
struct BindingLayers {
    prefixes: Vec<(KeymapId, Bound)>,
    waiting: Vec<WaitingRow>,
    resolved: FxHashMap<u64, Bound>,
    next: u64,
    slots: FxHashMap<(KeymapId, BoundSlot, OwnerClass), SmallVec<[Layer; 1]>>,
}

struct WaitingRow {
    bound: Bound,
    slot: SlotKey,
    origin: Option<super::source::Noted>,
    after_scheme: bool,
}

/// The option watcher has installed the selected scheme or restored the previous one.
pub fn bind_after_scheme(ed: &mut Editor) {
    if !super::source::scheme_change_pending(ed) {
        resume_waiting(ed, |row| row.after_scheme);
    }
}

/// Rows between removal and redefinition must neither modify the old buffer nor
/// force a new map ID. Keep the original handle valid for removal and rollback.
pub(crate) fn bind_waiting(ed: &mut Editor, id: KeymapId) {
    resume_waiting(ed, |row| !row.after_scheme && row.bound.map == id);
}

fn resume_waiting(ed: &mut Editor, ready: impl Fn(&WaitingRow) -> bool) {
    let Some(layers) = ed.ext.get_mut::<BindingLayers>() else {
        return;
    };
    let rows: Vec<_> = layers.waiting.extract_if(.., |row| ready(row)).collect();
    for WaitingRow {
        bound, slot, origin, ..
    } in rows
    {
        let Some(name) = ed.reg.keymaps.get(bound.map).map(|m| Arc::clone(&m.name)) else {
            continue;
        };
        let mut reg = Registrar::new(ed, bound.unit, bound.class);
        match bind_slot(&mut reg, &name, &slot.to_string(), slot, bound.binding) {
            Ok(actual) => {
                if let Some(origin) = origin {
                    super::source::note(ed, &actual, origin);
                }
                ed.ext
                    .get_or_default::<BindingLayers>()
                    .resolved
                    .insert(bound.layer, actual);
            }
            Err(err) => {
                let at = origin.map_or_else(|| name.to_string(), |o| o.origin().to_string());
                ed.message(format!("[ned][warning] {at}: {err}"));
            }
        }
    }
}

struct Layer {
    id: u64,
    unit: UnitId,
    // Only a rebind in the same class needs a binding to restore.
    previous: Option<Box<(Binding, UnitId)>>,
    origin: Option<super::source::Noted>,
}

/// Creates missing maps and prefixes. Binding and rollback both invalidate terminal routing.
pub fn bind(
    reg: &mut Registrar<'_>,
    map: &str,
    keys: &str,
    binding: Binding,
) -> Result<Bound, RegisterError> {
    bind_slot(reg, map, keys, SlotKey::parse(keys)?, binding)
}

/// Bind a row from a key file, scheme or user configuration.
pub fn bind_explicit(
    reg: &mut Registrar<'_>,
    map: &str,
    keys: &str,
    binding: Binding,
) -> Result<Bound, RegisterError> {
    bind_slot(reg, map, keys, SlotKey::parse_binding(keys)?, binding)
}

/// Install a previously parsed slot, retaining the original spelling for key file diagnostics.
pub fn bind_slot(
    reg: &mut Registrar<'_>,
    map: &str,
    keys: &str,
    slot: SlotKey,
    binding: Binding,
) -> Result<Bound, RegisterError> {
    let (class, unit) = (reg.class(), reg.unit());
    let mut at = reg.binding_keymap(map);
    let retired = reg.editor().reg.keymaps.get(at).and_then(|km| km.retired);
    // A suffix in the same init.lua chunk as a scheme change needs the new opener.
    let after_scheme = class > OwnerClass::Scheme
        && matches!(&slot, SlotKey::Keys(seq) if seq.keys().len() > 1)
        && super::source::scheme_change_pending(reg.editor());
    let waiting = (after_scheme || retired.is_some()).then(|| slot.clone());
    let mut steps = SmallVec::new();
    let slot = match slot {
        SlotKey::Default => BoundSlot::Default,
        SlotKey::Printable => BoundSlot::Printable,
        SlotKey::Keys(KeySeq::Remap(name)) => BoundSlot::Remap(reg.editor().reg.commands.id(&name).ok_or(
            RegisterError::Unknown {
                what: "command",
                name,
            },
        )?),
        SlotKey::Keys(KeySeq::Keys(seq)) => {
            let (&last, prefix) = seq.split_last().ok_or(KeyParseError::Empty)?;
            let prefix = if waiting.is_some() { &[] } else { prefix };
            for &key in prefix {
                let current = reg.editor().reg.keymaps.get(at);
                let place = current.map(|km| Arc::clone(&km.name));
                let name = || format!("{} {key}", place.as_deref().unwrap_or(map));
                let row = current
                    .and_then(|km| km.slot(key))
                    .and_then(|s| s.classes().find(|(c, _, _)| *c <= class));
                if let Some(sub) = row.and_then(|(_, b, _)| match b {
                    Binding::When(..) => b.prefixes().next(),
                    _ => None,
                }) {
                    let place = reg.editor().reg.keymaps.name_of(sub).cloned().unwrap_or_default();
                    release_prefixes(reg.editor(), &steps, class, unit);
                    return Err(RegisterError::Invalid(
                        format!("{} opens {place} conditionally; bind the key in {place}", name()).into(),
                    ));
                }
                let sub = match row {
                    Some((_, Binding::Prefix(sub), _)) => *sub,
                    Some((c, _, _)) if c == class => {
                        release_prefixes(reg.editor(), &steps, class, unit);
                        return Err(RegisterError::Invalid(
                            format!("{} is bound to a command, not a prefix", name()).into(),
                        ));
                    }
                    _ => reg.prefix_keymap(&name()),
                };
                // A named prefix owns its suffix. A user binding there must not also
                // pin the scheme's opener (or any implicit prefix leading to it).
                let maps = &reg.editor().reg.keymaps;
                if maps.get(sub).is_some_and(|km| !km.implicit_prefix) {
                    release_prefixes(reg.editor(), &steps, class, unit);
                    steps.clear();
                } else if let Some(step) = claim_prefix(reg.editor(), (at, key, sub), class, unit) {
                    steps.push(step);
                }
                at = sub;
            }
            BoundSlot::Key(last)
        }
    };
    let layers = reg.editor().ext.get_or_default::<BindingLayers>();
    let layer = layers.next;
    layers.next += 1;
    let bound = Bound {
        map: at,
        slot,
        class,
        unit,
        binding,
        layer,
        path: (!steps.is_empty()).then(|| {
            Rc::new(PrefixPath {
                steps,
                released: Cell::new(false),
            })
        }),
    };
    let undo = bound.clone();
    reg.record(move |cx| unbind(cx.editor(), &undo));
    if let Some(slot) = waiting {
        let layers = reg.editor().ext.get_or_default::<BindingLayers>();
        layers.waiting.push(WaitingRow {
            bound: bound.clone(),
            slot,
            origin: None,
            after_scheme,
        });
        return Ok(bound);
    }
    // A reference used as the destination of set() is only a name. Installing it
    // on a key is what makes the referenced map a prefix.
    for id in bound
        .binding
        .prefixes()
        .filter(|_| matches!(slot, BoundSlot::Key(_)))
    {
        // A prefix declares a place even if its optional description went away.
        if let Some(km) = reg.editor().reg.keymaps.get(id)
            && km.retired == Some(super::places::Holder::Place)
        {
            let name = Arc::clone(&km.name);
            reg.reclaim_keymap(&name, super::places::Holder::Place);
        }
        reg.declare_keymap(id);
    }
    let previous = put(reg.editor(), at, slot, class, Some((bound.binding.clone(), unit)));
    reg.note_key_file_rebind(map, keys, previous.as_ref());
    let layers = reg.editor().ext.get_or_default::<BindingLayers>();
    layers.slots.entry((at, slot, class)).or_default().push(Layer {
        id: layer,
        unit,
        previous: previous.map(Box::new),
        origin: None,
    });
    if class != OwnerClass::Base {
        layers
            .prefixes
            .extend(bound.binding.prefixes().map(|id| (id, bound.clone())));
    }
    reg.editor().bindings_changed();
    Ok(bound)
}

/// Keep the actual binding handle so even a covered row and its implicit path can be undone.
pub(super) fn check_prefixes(
    ed: &mut Editor,
    units: &[(UnitId, OwnerClass)],
) -> FxHashMap<(UnitId, OwnerClass), super::source::UnknownMaps> {
    let mut unknown = FxHashMap::default();
    let Some(layers) = ed.ext.get_mut::<BindingLayers>() else {
        return unknown;
    };
    for row in layers.waiting.iter().filter(|row| !row.after_scheme) {
        let owner = (row.bound.unit, row.bound.class);
        if units.contains(&owner)
            && let Some(name) = ed.reg.keymaps.name_of(row.bound.map)
        {
            let rows = unknown.entry(owner).or_default();
            if !rows.iter().any(|(map, _)| map == name) {
                rows.push((Arc::clone(name), row.origin.as_ref().map(|o| o.origin())));
            }
        }
    }
    let mut pending: Vec<_> = layers
        .prefixes
        .extract_if(.., |(_, b)| units.contains(&(b.unit, b.class)))
        .collect();
    // Removing a leaf can empty a prefix reached from another row or another file.
    loop {
        let before = pending.len();
        pending.retain(|(id, bound)| {
            let Some(group) = ed.reg.keymaps.get(*id) else {
                return false;
            };
            if ed.reg.keymaps.name_of(*id).is_some()
                && (group.implicit_prefix || super::places::Wanted::Place.exists(ed, &group.name))
            {
                return true;
            }
            if let Some(layer) = ed
                .ext
                .get::<BindingLayers>()
                .and_then(|l| l.slots.get(&(bound.map, bound.slot, bound.class)))
                .and_then(|stack| stack.iter().find(|l| l.id == bound.layer))
            {
                unknown
                    .entry((bound.unit, bound.class))
                    .or_default()
                    .push((Arc::clone(&group.name), layer.origin.as_ref().map(|o| o.origin())));
                unbind(ed, bound);
            }
            false
        });
        if pending.len() == before {
            return unknown;
        }
    }
}

/// A covered binding can be removed before its successor. Once the last sequence
/// under an implicit prefix goes, the map's parents answer for that key again.
pub fn unbind(ed: &mut Editor, bound: &Bound) {
    if take_back(ed, bound) {
        ed.bindings_changed();
    }
}

/// Rollback restores the previous definition only if this one is still in place.
pub fn define(
    reg: &mut Registrar<'_>,
    name: &str,
    doc: Option<Arc<str>>,
    parents: Option<&[KeymapId]>,
) -> Result<KeymapId, RegisterError> {
    if let Some(parents) = parents
        && let Some(id) = reg.editor().reg.keymaps.id(name)
        && parents
            .iter()
            .any(|&p| p == id || walk_parents(reg.editor(), p, usize::MAX).contains(&id))
    {
        return Err(RegisterError::Invalid(Arc::from(format!(
            "keymap `{name}` cannot inherit from itself"
        ))));
    }
    if reg.class() != OwnerClass::Base {
        super::places::declare(reg, name)?;
    }
    let id = reg.keymap(name);
    let ed = reg.editor();
    let Some(km) = ed.reg.keymaps.get_mut(id) else {
        return Err(RegisterError::Unknown {
            what: "keymap",
            name: Arc::from(name),
        });
    };
    let doc_change = doc.map(|doc| (std::mem::replace(&mut km.doc, Arc::clone(&doc)), doc));
    let parents_change = parents.map(|parents| {
        let parents: SmallVec<[KeymapId; 2]> = SmallVec::from_slice(parents);
        (std::mem::replace(&mut km.parents, parents.clone()), parents)
    });
    // Hints and help also depend on the doc for a prefix's label.
    let changed = doc_change.is_some() || parents_change.is_some();
    reg.record(move |cx| {
        let ed = cx.editor();
        let Some(km) = ed.reg.keymaps.get_mut(id) else {
            return;
        };
        let mut restored = false;
        if let Some((old, set)) = doc_change
            && Arc::ptr_eq(&km.doc, &set)
        {
            km.doc = old;
            restored = true;
        }
        if let Some((old, set)) = parents_change
            && km.parents == set
        {
            km.parents = old;
            restored = true;
        }
        if restored {
            ed.bindings_changed();
        }
    });
    if changed {
        reg.editor().bindings_changed();
    }
    Ok(id)
}

/// Named Rust predicates let key files specify conditions without entering Lua during lookup.
#[derive(Default)]
pub struct NamedPredicates(FxHashMap<Arc<str>, Predicate>);

pub fn define_predicate(
    reg: &mut Registrar<'_>,
    name: &str,
    predicate: Predicate,
) -> Result<(), RegisterError> {
    let named = reg.editor().ext.get_or_default::<NamedPredicates>();
    if named.0.contains_key(name) {
        return Err(RegisterError::Duplicate {
            what: "key predicate",
            name: Arc::from(name),
        });
    }
    let name: Arc<str> = Arc::from(name);
    named.0.insert(Arc::clone(&name), predicate);
    reg.record(move |cx| {
        if let Some(named) = cx.editor().ext.get_mut::<NamedPredicates>() {
            named.0.remove(&name);
        }
    });
    Ok(())
}

pub fn named_predicate(ed: &Editor, name: &str) -> Option<Predicate> {
    let (name, predicate) = ed.ext.get::<NamedPredicates>()?.0.get_key_value(name)?;
    Some(Predicate::Named(Arc::clone(name), Box::new(predicate.clone())))
}

/// Without a window every predicate holds. With one, scripts cannot run inside `update`.
pub fn holds_in(cx: &mut Cx<'_>, predicate: &Predicate, view: Option<ViewId>) -> bool {
    let Some(view) = view else {
        return true;
    };
    match predicate {
        Predicate::Rust(f) => f(&cx.reader()),
        Predicate::Key(f) => {
            let ed: &Editor = cx.editor();
            ed.views
                .get(view)
                .is_some_and(|v| f(&KeyCtx::outside(ed, view, v.buffer)))
        }
        Predicate::Script(_) => false,
        Predicate::Named(_, inner) => holds_in(cx, inner, Some(view)),
    }
}

/// The maps `map` inherits from, depth first up to `MAX_PARENT_DEPTH`, without `map` itself.
pub fn ancestors(ed: &Editor, map: KeymapId) -> SmallVec<[KeymapId; 8]> {
    walk_parents(ed, map, MAX_PARENT_DEPTH)
}

fn walk_parents(ed: &Editor, map: KeymapId, limit: usize) -> SmallVec<[KeymapId; 8]> {
    let mut out: SmallVec<[KeymapId; 8]> = SmallVec::new();
    let mut todo: SmallVec<[(KeymapId, usize); 8]> = SmallVec::new();
    let parents_of = |of: KeymapId| {
        ed.reg
            .keymaps
            .get(of)
            .map(|km| km.parents.clone())
            .unwrap_or_default()
    };
    todo.extend(parents_of(map).iter().rev().map(|&p| (p, 1)));
    while let Some((at, depth)) = todo.pop() {
        if depth > limit || out.contains(&at) {
            continue;
        }
        out.push(at);
        todo.extend(parents_of(at).iter().rev().map(|&p| (p, depth + 1)));
    }
    out
}

/// Follow the map's own prefixes, excluding parents.
pub fn slot_at<'e>(ed: &'e Editor, map: KeymapId, at: &SlotKey) -> Option<&'e Slot> {
    let (map, slot) = place_at(ed, map, at)?;
    let km = ed.reg.keymaps.get(map)?;
    let found = slot.of(km);
    match slot {
        BoundSlot::Default | BoundSlot::Printable => found.filter(|s| !s.is_empty()),
        BoundSlot::Key(_) | BoundSlot::Remap(_) => found,
    }
}

pub fn place_at(ed: &Editor, map: KeymapId, at: &SlotKey) -> Option<(KeymapId, BoundSlot)> {
    match at {
        SlotKey::Keys(seq) => located(ed, map, seq),
        SlotKey::Default => Some((map, BoundSlot::Default)),
        SlotKey::Printable => Some((map, BoundSlot::Printable)),
    }
}

fn located(ed: &Editor, map: KeymapId, seq: &KeySeq) -> Option<(KeymapId, BoundSlot)> {
    if let Some(command) = seq.remap() {
        return Some((map, BoundSlot::Remap(ed.reg.commands.id(command)?)));
    }
    let (&last, prefix) = seq.keys().split_last()?;
    let mut at = map;
    for &key in prefix {
        match ed.reg.keymaps.get(at)?.lookup(key)? {
            Binding::Prefix(sub) => at = *sub,
            _ => return None,
        }
    }
    Some((at, BoundSlot::Key(last)))
}

fn put(
    ed: &mut Editor,
    map: KeymapId,
    slot: BoundSlot,
    class: OwnerClass,
    binding: Option<(Binding, UnitId)>,
) -> Option<(Binding, UnitId)> {
    let km = ed.reg.keymaps.get_mut(map)?;
    slot.put(km, class, binding)
}

pub fn binding_origin(
    ed: &Editor,
    map: KeymapId,
    slot: BoundSlot,
    class: OwnerClass,
    unit: UnitId,
) -> Option<&super::source::Noted> {
    ed.ext
        .get::<BindingLayers>()?
        .slots
        .get(&(map, slot, class))?
        .iter()
        .rfind(|layer| layer.unit == unit)?
        .origin
        .as_ref()
}

fn take_back(ed: &mut Editor, bound: &Bound) -> bool {
    let key = (bound.map, bound.slot, bound.class);
    let layers = ed.ext.get_or_default::<BindingLayers>();
    if let Some(actual) = layers.resolved.remove(&bound.layer) {
        return take_back(ed, &actual);
    }
    layers.waiting.retain(|row| row.bound.layer != bound.layer);
    layers.prefixes.retain(|(_, b)| b.layer != bound.layer);
    let layers = &mut layers.slots;
    let Some(stack) = layers.get_mut(&key) else {
        return false;
    };
    let Some(at) = stack.iter().position(|layer| layer.id == bound.layer) else {
        return false;
    };
    let Layer { previous, .. } = stack.remove(at);
    let matches = |(b, owner): &(Binding, UnitId)| *owner == bound.unit && b.same(&bound.binding);
    if let Some(next) = stack.get_mut(at) {
        // Removing a covered binding splices it out of its successor's restoration chain.
        if next.previous.as_deref().is_some_and(matches) {
            next.previous = previous;
        }
        bound.release_prefixes(ed);
        return false;
    }
    if stack.is_empty() {
        layers.remove(&key);
    }
    let holds = ed
        .reg
        .keymaps
        .get(bound.map)
        .and_then(|km| bound.slot.of(km))
        .and_then(|s| s.get(bound.class))
        .is_some_and(matches);
    if !holds {
        bound.release_prefixes(ed);
        return false;
    }
    let previous = previous
        .map(|entry| *entry)
        .filter(|(_, owner)| *owner == bound.unit || ed.units.get(*owner).is_some());
    put(ed, bound.map, bound.slot, bound.class, previous);
    bound.release_prefixes(ed);
    true
}

/// Each nested registration keeps its own class's route to the leaf. A scheme can
/// then replace a lower-class prefix with a command without cutting off user keys.
type PrefixEdge = (KeymapId, Key, KeymapId);

#[derive(Debug)]
struct PrefixStep {
    edge: PrefixEdge,
    first_for_unit: bool,
}

#[derive(Debug)]
struct PrefixPath {
    steps: SmallVec<[PrefixStep; 2]>,
    released: Cell<bool>,
}

#[derive(Default)]
struct PrefixOwners(FxHashMap<(PrefixEdge, OwnerClass), SmallVec<[PrefixOwner; 1]>>);

struct PrefixOwner {
    unit: UnitId,
    bindings: usize,
}

/// The slot names only the first unit using an implicit prefix. Later units
/// may have bound their own sequences under the same prefix.
pub(super) fn uses_prefix(ed: &Editor, edge: PrefixEdge, class: OwnerClass, unit: UnitId) -> bool {
    ed.ext
        .get::<PrefixOwners>()
        .and_then(|owners| owners.0.get(&(edge, class)))
        .is_some_and(|users| users.iter().any(|owner| owner.unit == unit))
}

/// Explicit prefix bindings already own their slot. Implicit prefixes last until
/// every sequence using that edge in the same class is removed or rolled back.
fn claim_prefix(ed: &mut Editor, edge: PrefixEdge, class: OwnerClass, unit: UnitId) -> Option<PrefixStep> {
    let owners = ed.ext.get_or_default::<PrefixOwners>();
    let first_for_unit = if let Some(users) = owners.0.get_mut(&(edge, class)) {
        if let Some(owner) = users.iter_mut().find(|owner| owner.unit == unit) {
            owner.bindings += 1;
            false
        } else {
            users.push(PrefixOwner { unit, bindings: 1 });
            true
        }
    } else {
        let (map, key, sub) = edge;
        let km = ed.reg.keymaps.get_mut(map)?;
        if km.slot(key).is_some_and(|s| s.get(class).is_some()) {
            return None;
        }
        km.set(key, class, Some((Binding::Prefix(sub), unit)));
        owners.0.insert(
            (edge, class),
            smallvec::smallvec![PrefixOwner { unit, bindings: 1 }],
        );
        true
    };
    Some(PrefixStep { edge, first_for_unit })
}

fn release_prefixes(ed: &mut Editor, steps: &[PrefixStep], class: OwnerClass, unit: UnitId) {
    for step in steps.iter().rev() {
        let (map, key, sub) = step.edge;
        let edge = ((map, key, sub), class);
        let owners = ed.ext.get_or_default::<PrefixOwners>();
        let Some(users) = owners.0.get_mut(&edge) else {
            continue;
        };
        let Some(i) = users.iter().position(|owner| owner.unit == unit) else {
            continue;
        };
        users[i].bindings -= 1;
        if users[i].bindings > 0 {
            continue;
        }
        users.remove(i);
        let next = users.first().map(|owner| owner.unit);
        if next.is_none() {
            owners.0.remove(&edge);
        }
        let owns = |entry: &(Binding, UnitId)| matches!(entry, (Binding::Prefix(found), owner) if *found == sub && *owner == unit);
        let replacement = next.map(|owner| (Binding::Prefix(sub), owner));
        // An implicit prefix starts with a free slot. Its first cover now
        // holds that prefix as its predecessor until the cover is removed.
        if let Some(first) = ed
            .ext
            .get_mut::<BindingLayers>()
            .and_then(|layers| layers.slots.get_mut(&(map, BoundSlot::Key(key), class)))
            .and_then(|stack| stack.first_mut())
            && first.previous.as_deref().is_some_and(owns)
        {
            first.previous = replacement.map(Box::new);
        } else if let Some(km) = ed.reg.keymaps.get_mut(map)
            && km.slot(key).and_then(|s| s.get(class)).is_some_and(owns)
        {
            km.set(key, class, replacement);
        }
    }
}

impl Bound {
    fn release_prefixes(&self, ed: &mut Editor) {
        if let Some(path) = &self.path
            && !path.released.replace(true)
        {
            release_prefixes(ed, &path.steps, self.class, self.unit);
        }
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_inheritance_is_bounded_for_lookup_but_cannot_cycle() {
        let mut f = crate::keymap::testing::Fixture::new();
        let mut reg = f.reg(OwnerClass::User);
        let mut last = reg.keymap("root");
        for i in 0..20 {
            last = define(&mut reg, &format!("next-{i}"), None, Some(&[last])).unwrap();
        }
        assert_eq!(ancestors(reg.editor(), last).len(), MAX_PARENT_DEPTH);
        assert!(define(&mut reg, "root", None, Some(&[last])).is_err());
    }

    #[test]
    fn unbinding_does_not_overwrite_a_direct_slot_change() {
        let mut f = crate::keymap::testing::Fixture::new();
        let class = OwnerClass::User;
        let bound = bind(&mut f.reg(class), "bindings", "a", Binding::command("test")).unwrap();
        put(
            &mut f.ed,
            bound.map,
            bound.slot,
            class,
            Some((Binding::Hide, bound.unit)),
        );
        unbind(&mut f.ed, &bound);
        let map = f.ed.reg.keymaps.get(bound.map).unwrap();
        assert!(matches!(
            bound.slot.of(map).and_then(|slot| slot.get(class)),
            Some((Binding::Hide, _))
        ));
    }

    #[test]
    fn removing_a_covered_binding_skips_it_even_when_the_commands_are_identical() {
        let mut f = crate::keymap::testing::Fixture::new();
        f.commands(&["test.first", "test.second"]);
        f.key("global", "C-c", "test.first");
        let mut layer = || {
            bind(
                &mut f.reg(OwnerClass::User),
                "global",
                "C-c",
                Binding::command("test.second"),
            )
            .unwrap()
        };
        let older = layer();
        let newer = layer();
        unbind(&mut f.ed, &older);
        assert_eq!(f.resolve("C-c"), "test.second");
        unbind(&mut f.ed, &newer);
        assert_eq!(f.resolve("C-c"), "test.first");
    }

    #[test]
    fn unbinding_drops_the_prefixes_it_made_so_the_parents_answer_again() {
        use crate::keymap::layer::{LayerDef, LayerWhen, register};
        use crate::keymap::testing::Fixture;

        let mut f = Fixture::new();
        f.commands(&["user.a", "user.b", "user.c"]);
        f.key("user-parent", "C-c", "user.b");
        let parent = f.reg(OwnerClass::Base).keymap("user-parent");
        let child = define(&mut f.reg(OwnerClass::Base), "user-map", None, Some(&[parent])).expect("the map");
        let layer = LayerDef {
            name: Arc::from("user"),
            priority: 700,
            keymap: child,
            when: LayerWhen::Always,
            owner: UnitId::default(),
            registered: 0,
        };
        register(&mut f.reg(OwnerClass::Base), layer).expect("a layer");
        assert_eq!(f.resolve("C-c"), "user.b");
        let deep = bind(
            &mut f.reg(OwnerClass::User),
            "user-map",
            "C-c x y",
            Binding::command("user.a"),
        )
        .expect("a binding");
        assert_eq!(f.resolve("C-c"), "prefix", "the new prefix shadows the parent");
        let kept = bind(
            &mut f.reg(OwnerClass::User),
            "user-map",
            "C-c z",
            Binding::command("user.c"),
        )
        .expect("a binding");
        unbind(&mut f.ed, &deep);
        assert_eq!(f.resolve("C-c x y"), "undefined");
        assert_eq!(f.resolve("C-c x"), "undefined", "the emptied `C-c x` went");
        assert_eq!(f.resolve("C-c z"), "user.c", "`C-c` still leads to a binding");
        let cover = bind(
            &mut f.reg(OwnerClass::User),
            "user-map",
            "C-c",
            Binding::command("user.a"),
        )
        .unwrap();
        unbind(&mut f.ed, &kept);
        assert_eq!(f.resolve("C-c"), "user.a", "the covering command stays");
        unbind(&mut f.ed, &cover);
        assert_eq!(f.resolve("C-c"), "user.b", "the parent answers again");
    }
}
