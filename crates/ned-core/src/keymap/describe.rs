// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Key bindings as help and hints see them. Verify candidate keys against dispatch in the invoking view.

use std::borrow::Cow;
use std::sync::Arc;

use ned_base::{BufferId, CommandId, KeymapId, ModeId, StateId, UnitId, ViewId};
use ned_display::{ChordSet, Key, KeyCode, KeySeq, Mods};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::layer::{self, Layer, LayerKind, LayerWhen, priority};
use super::map::{Binding, BoundSlot, CommandCall, PrefixScale, Slot, SlotKey};
use super::repeat::Repeat;
use super::resolve::{self, Lookup, LookupOpts, Outcome, Resolver, Via, walk};
use super::source::{self, Origin};
use crate::command::{CmdError, CmdFlags, CommandDef};
use crate::cx::{AsyncCx, ReadCx};
use crate::editor::Editor;
use crate::registry::{OwnerClass, RegisterError, Registrar};

/// Deeper prefix sequences are omitted from listings.
const MAX_KEYS: usize = 6;
/// Display cells per hint, including the `+` for a prefix.
pub(super) const MAX_DESCRIPTION: usize = 27;

#[derive(Clone, Debug)]
pub struct Entry {
    pub at: SlotKey,
    pub binding: Binding,
    pub class: OwnerClass,
    pub unit: UnitId,
    /// Lower owner classes, highest first.
    pub shadowed: SmallVec<[OwnerClass; 3]>,
    pub origin: Option<Origin>,
}

/// Includes prefix maps but excludes parents.
pub fn bindings(ed: &Editor, map: KeymapId) -> Vec<Entry> {
    let mut entries = all_bindings(ed, map);
    entries.retain(|e| binding_offered(ed, &e.binding));
    entries
}

pub fn binding_offered(ed: &Editor, binding: &Binding) -> bool {
    command_of(binding).is_none_or(|name| ed.reg.commands.unavailable(name).is_none())
}

pub(super) fn all_bindings(ed: &Editor, map: KeymapId) -> Vec<Entry> {
    let mut out = Vec::new();
    collect(ed, map, &mut SmallVec::new(), &mut Path::new(), &mut out);
    out.sort_by_cached_key(|e| match &e.at {
        SlotKey::Keys(seq) => (seq.keys().len(), seq.to_string()),
        at => (0, at.to_string()),
    });
    let Some(km) = ed.reg.keymaps.get(map) else {
        return out;
    };
    let mut remaps: Vec<(Arc<str>, CommandId, &Slot)> = km
        .remaps()
        .filter_map(|(&command, slot)| Some((Arc::clone(&ed.reg.commands.get(command)?.name), command, slot)))
        .collect();
    remaps.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, command, slot) in remaps {
        out.extend(entry(
            ed,
            (map, BoundSlot::Remap(command)),
            SlotKey::Keys(KeySeq::Remap(name)),
            slot,
        ));
    }
    out.extend(entry(
        ed,
        (map, BoundSlot::Default),
        SlotKey::Default,
        km.default_slot(),
    ));
    out.extend(entry(
        ed,
        (map, BoundSlot::Printable),
        SlotKey::Printable,
        km.printable_slot(),
    ));
    out
}

/// Track the current path to break cycles without losing alternative prefixes.
type Path = SmallVec<[KeymapId; 8]>;

fn collect(
    ed: &Editor,
    map: KeymapId,
    prefix: &mut SmallVec<[Key; 4]>,
    path: &mut Path,
    out: &mut Vec<Entry>,
) {
    let Some(km) = ed.reg.keymaps.get(map) else {
        return;
    };
    if path.contains(&map) || prefix.len() >= MAX_KEYS {
        return;
    }
    path.push(map);
    for (&key, slot) in km.bindings() {
        prefix.push(key);
        let at = SlotKey::Keys(KeySeq::Keys(prefix.clone()));
        if let Some(e) = entry(ed, (map, BoundSlot::Key(key)), at, slot) {
            if let Binding::Prefix(sub) = super::conflicts::unwrapped(&e.binding) {
                collect(ed, *sub, prefix, path, out);
            }
            out.push(e);
        }
        prefix.pop();
    }
    path.pop();
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandBinding {
    pub at: SlotKey,
    pub map: Arc<str>,
    pub class: OwnerClass,
    /// The command's doc may not describe a variant with fixed arguments.
    pub with_args: bool,
}

struct RemapSource {
    from: CommandId,
    keys: rustc_hash::FxHashSet<SmallVec<[Key; 4]>>,
}

fn remap_sources<'a>(ed: &'a Editor, command: &str) -> FxHashMap<&'a Arc<str>, RemapSource> {
    let mut sources = FxHashMap::default();
    for (_, map) in ed.reg.keymaps.iter() {
        for (&from, slot) in map.remaps() {
            if slot
                .applicable()
                .any(|(_, b)| command_of(b).is_some_and(|name| &**name == command))
                && let Some(def) = ed.reg.commands.get(from)
            {
                sources.entry(&def.name).or_insert_with(|| RemapSource {
                    from,
                    keys: Default::default(),
                });
            }
        }
    }
    sources
}

fn named_maps(ed: &Editor) -> impl Iterator<Item = (KeymapId, &super::map::Keymap)> {
    ed.reg.keymaps.iter().filter(|(_, m)| !m.implicit_prefix)
}

fn direct_bindings<'a>(
    ed: &'a Editor,
    command: &str,
    found: &mut Vec<CommandBinding>,
) -> FxHashMap<&'a Arc<str>, RemapSource> {
    let mut sources = remap_sources(ed, command);
    for (id, map) in named_maps(ed) {
        let mut record = |at, class, with_args| {
            found.push(CommandBinding {
                at,
                map: Arc::clone(&map.name),
                class,
                with_args,
            });
        };
        visit_command_keys(
            ed,
            &[id],
            &mut SmallVec::new(),
            &mut Vec::new(),
            &mut |keys, call, class| {
                if call.name.as_ref() == command {
                    record(
                        SlotKey::Keys(KeySeq::Keys(keys.clone())),
                        class,
                        call.args.is_some(),
                    );
                }
                if let Some(source) = sources.get_mut(&call.name) {
                    source.keys.insert(keys.clone());
                }
            },
        );
        for (at, which) in [
            (SlotKey::Default, BoundSlot::Default),
            (SlotKey::Printable, BoundSlot::Printable),
        ] {
            resolve::possible(ed, &[id], which, &mut |hit| {
                if let resolve::Hit::Binding(found) = hit
                    && let Binding::Command(call) = found.binding
                    && call.name.as_ref() == command
                {
                    record(at.clone(), found.class, call.args.is_some());
                }
            });
        }
    }
    sources
}

/// The bindings of `command` in named keymaps, independent of which layers a view activates.
pub fn command_bindings(ed: &Editor, command: &str) -> Vec<CommandBinding> {
    let mut found = Vec::new();
    for (name, source) in direct_bindings(ed, command, &mut found) {
        for (id, map) in named_maps(ed) {
            source.visit(ed, id, command, name, |keys, class, with_args| {
                found.push(CommandBinding {
                    at: SlotKey::Keys(keys),
                    map: Arc::clone(&map.name),
                    class,
                    with_args,
                });
            });
        }
    }
    found.sort_by_cached_key(|b| (Arc::clone(&b.map), b.at.to_string(), b.class, b.with_args));
    found.dedup();
    found
}

impl RemapSource {
    /// Conditional remaps share source keys even when their owners and arguments differ.
    fn visit(
        &self,
        ed: &Editor,
        id: KeymapId,
        command: &str,
        name: &Arc<str>,
        mut record: impl FnMut(KeySeq, OwnerClass, bool),
    ) {
        let slot = BoundSlot::Remap(self.from);
        let mut variants = SmallVec::<[_; 2]>::new();
        resolve::possible(ed, &[id], slot, &mut |hit| {
            if let resolve::Hit::Binding(found) = hit
                && let Binding::Command(call) = found.binding
                && call.name.as_ref() == command
            {
                let variant = (found.class, call.args.is_some());
                if !variants.contains(&variant) {
                    variants.push(variant);
                    record(KeySeq::Remap(Arc::clone(name)), variant.0, variant.1);
                }
            }
        });
        if variants.is_empty() || self.keys.is_empty() {
            return;
        }
        // A higher layer can replace the remap itself, independently of the key.
        let (maps, above) = layer::inactive_maps(ed, id);
        if above > 0
            && !resolve::any_possible(ed, &maps[..above], slot, |hit| {
                matches!(hit, resolve::Hit::Nothing | resolve::Hit::Hidden)
            })
        {
            return;
        }
        for keys in &self.keys {
            if may_run(ed, &maps, keys, name) {
                for &(class, with_args) in &variants {
                    record(KeySeq::Keys(keys.clone()), class, with_args);
                }
            }
        }
    }
}

/// Dispatch only remaps once.
fn may_run(ed: &Editor, maps: &[KeymapId], keys: &[Key], name: &str) -> bool {
    let Some((&key, rest)) = keys.split_first() else {
        return false;
    };
    resolve::any_possible(ed, maps, BoundSlot::Key(key), |hit| match hit {
        resolve::Hit::Binding(found) if rest.is_empty() && found.via == Via::Key => {
            matches!(found.binding, Binding::Command(call) if &*call.name == name)
        }
        resolve::Hit::Prefix(sub, _) => may_run(ed, &sub, rest, name),
        _ => false,
    })
}

pub(super) fn has_key(ed: &Editor, map: KeymapId, command: &str) -> bool {
    has_key_matching(ed, map, |name| name == command)
}

/// Whether a key in this map, its parents or its reachable prefixes runs a matching command.
pub(crate) fn has_key_matching(ed: &Editor, map: KeymapId, matches: impl Fn(&str) -> bool) -> bool {
    // Most commands checked at startup have a direct key. Only walk prefixes if needed.
    if ed.reg.keymaps.get(map).is_some_and(|km| {
        km.bindings().any(|(_, slot)| {
            slot.applicable()
                .any(|(_, binding)| command_of(binding).is_some_and(|name| matches(name)))
        })
    }) {
        return true;
    }
    let mut found = false;
    visit_command_keys(
        ed,
        &[map],
        &mut SmallVec::new(),
        &mut Vec::new(),
        &mut |_, call, _| {
            found |= matches(&call.name);
        },
    );
    found
}

fn visit_command_keys(
    ed: &Editor,
    maps: &[KeymapId],
    keys: &mut SmallVec<[Key; 4]>,
    path: &mut Vec<resolve::Cursor>,
    record: &mut impl FnMut(&SmallVec<[Key; 4]>, &CommandCall, OwnerClass),
) {
    if path.iter().any(|cursor| cursor.as_slice() == maps) {
        return;
    }
    path.push(resolve::Cursor::from_slice(maps));
    for key in resolve::bound_keys(ed, maps) {
        keys.push(key);
        resolve::possible(ed, maps, BoundSlot::Key(key), &mut |hit| match hit {
            resolve::Hit::Binding(found) if found.via == Via::Key => {
                if let Binding::Command(call) = found.binding {
                    record(keys, call, found.class);
                }
            }
            resolve::Hit::Prefix(mut sub, _) => {
                // Repeated maps in a merged prefix have the same bindings and priority as their first visit.
                let mut seen = rustc_hash::FxHashSet::default();
                sub.retain(|id| seen.insert(*id));
                visit_command_keys(ed, &sub, keys, path, record);
            }
            _ => {}
        });
        keys.pop();
    }
    path.pop();
}

/// `place` identifies the original slot. `at` includes the prefix used to reach it.
fn entry(ed: &Editor, place: (KeymapId, BoundSlot), at: SlotKey, slot: &Slot) -> Option<Entry> {
    let mut classes = slot.classes();
    let (class, binding, unit) = classes.next()?;
    Some(Entry {
        at,
        binding: binding.clone(),
        class,
        unit,
        shadowed: classes.map(|(class, _, _)| class).collect(),
        origin: source::origin(ed, place.0, place.1, class, unit),
    })
}

#[derive(Clone, Debug)]
pub struct KeyHelp {
    pub lookup: Lookup,
    /// Owners of the deciding slot, highest first.
    pub classes: Vec<(OwnerClass, Binding, UnitId)>,
    /// Set when `keys.mode_map` disables the major chain, unless a local map replaces it.
    pub major_off: Option<ModeId>,
    /// What the modal state overrides on this line, if a context layer binds the keys differently.
    pub shadows: Option<Lookup>,
}

pub fn describe_key(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, keys: &[Key]) -> KeyHelp {
    let mut lookup = resolve::lookup(rcx, core, view, keys, LookupOpts::default());
    if lookup.extends_selection(rcx.editor()) {
        lookup.keys = KeySeq::Keys(SmallVec::from_slice(keys));
    }
    let shadows = shadowed_here(rcx, core, view, keys, &lookup);
    let ed = rcx.editor();
    let classes = lookup
        .source
        .as_ref()
        .and_then(|source| {
            let km = ed.reg.keymaps.get(source.effective().map)?;
            source.effective_slot()?.of(km)
        })
        .map(|slot| slot.classes().map(|(c, b, u)| (c, b.clone(), u)).collect())
        .unwrap_or_default();
    KeyHelp {
        lookup,
        classes,
        major_off: layer::major_off(ed, view),
        shadows,
    }
}

fn shadowed_here(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    keys: &[Key],
    lookup: &Lookup,
) -> Option<Lookup> {
    lookup
        .source
        .as_ref()
        .filter(|source| matches!(source.layer.kind, LayerKind::State(_)))?;
    let opts = LookupOpts {
        modal: false,
        ..LookupOpts::default()
    };
    let under = resolve::lookup(rcx, core, view, keys, opts);
    let context = under.source.as_ref().is_some_and(|source| {
        source.layer.priority < priority::STATE
            && !matches!(source.layer.kind, LayerKind::Global | LayerKind::Transient(_))
    });
    let differs = match (&under.outcome, &lookup.outcome) {
        (Outcome::Command(a), Outcome::Command(b)) => {
            a != b
                || under
                    .source
                    .as_ref()
                    .zip(lookup.source.as_ref())
                    .is_some_and(|(a, b)| {
                        !super::conflicts::same(&a.effective().binding, &b.effective().binding)
                    })
        }
        (Outcome::Command(_) | Outcome::Prefix, _) => true,
        _ => false,
    };
    (context && differs).then_some(under)
}

#[derive(Clone, Debug, Default)]
pub struct WhereIs {
    pub placements: Vec<Placement>,
    pub major_off: Option<ModeId>,
}

#[derive(Clone, Debug)]
pub struct Placement {
    pub keys: KeySeq,
    /// The layer whose binding runs the command (before a remap).
    pub layer: Layer,
    /// The map that supplied the remap, which may be a parent of the active map.
    pub remap: Option<KeymapId>,
    pub class: OwnerClass,
    /// No fixed arguments or prefix scaling.
    pub plain: bool,
    /// The command also names this argument variant in shortcut hints.
    selection_variant: bool,
    /// A jump key for lookups takes precedence over a key for the full history.
    lookup_variant: bool,
    /// Whether the user supplied the binding or the remap that selected this command.
    user: bool,
    pub args: Option<Arc<[crate::value::Value]>>,
}

impl Placement {
    fn for_hint(&self) -> bool {
        self.plain || self.selection_variant || self.lookup_variant
    }

    pub fn preferred(placements: &[Self]) -> Option<&KeySeq> {
        Self::preferred_for_hint(placements, &[])
    }

    /// Prefer `usual` among the built-ins that still work, after user bindings.
    pub fn preferred_for_hint<'a>(placements: &'a [Self], usual: &[&str]) -> Option<&'a KeySeq> {
        // Most commands in the palette have just one placement. Ranking
        // would format the key again and scan it for tie breakers.
        if let [only] = placements {
            return only.for_hint().then_some(&only.keys);
        }
        placements
            .iter()
            .filter(|p| p.for_hint())
            .min_by_key(|p| rank(p, usual))
            .map(|p| &p.keys)
    }
}

pub fn where_is(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, command: CommandId) -> WhereIs {
    where_is_with(rcx, core, view, command, LookupOpts::default())
}

/// Suspended menus omit transients so help shows the underlying buffer's keys.
pub fn where_is_with(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    command: CommandId,
    opts: LookupOpts,
) -> WhereIs {
    let ed = rcx.editor();
    WhereIs {
        placements: resolve::with_view(rcx, core, view, opts, |r| placements(ed, r, command))
            .unwrap_or_default(),
        major_off: layer::major_off(ed, view),
    }
}

/// Inside `update`, only key predicates can hold.
pub fn keys_in(ed: &Editor, buffer: BufferId, command: CommandId) -> Vec<KeySeq> {
    resolve::with_buffer(ed, buffer, |r| placements(ed, r, command))
        .unwrap_or_default()
        .into_iter()
        .map(|place| place.keys)
        .collect()
}

/// Painting a card can change window geometry and unrelated buffers without invalidating its bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingContext {
    inputs: BindingInputs,
    maps: SmallVec<[KeymapId; 4]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BindingInputs {
    view: ViewId,
    focus: Option<ViewId>,
    buffer: BufferId,
    state: StateId,
    mode: ModeId,
    bindings: u64,
    commands: u64,
    options: (u64, u64, u64),
    cursor: Option<CursorInputs>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CursorInputs {
    prefix: crate::command::Prefix,
    selection: (u64, u64),
    region: ned_text::RegionState,
    version: ned_base::Version,
}

impl BindingContext {
    /// The map-by-map reference follows the focused view, independently of edits and point movement.
    pub fn reference(ed: &mut Editor) -> Option<Self> {
        let view = ed.focused_view(ed.focused_frame()?)?;
        let mut context = Self::capture(ed, view)?;
        context.inputs.cursor = None;
        Some(context)
    }

    pub fn capture(ed: &mut Editor, view: ViewId) -> Option<Self> {
        let buffer = ed.views.get(view)?.buffer;
        ed.flush(buffer);
        Some(Self {
            inputs: BindingInputs::of(ed, view)?,
            maps: resolve::active_maps(ed, view),
        })
    }
}

impl BindingInputs {
    pub(crate) fn of(ed: &Editor, view: ViewId) -> Option<Self> {
        let v = ed.views.get(view)?;
        let buffer = v.buffer;
        let b = ed.buffers.get(buffer)?;
        Some(Self {
            view,
            focus: ed.focused_frame().and_then(|frame| ed.focused_view(frame)),
            buffer,
            state: b.modal.state,
            mode: b.major,
            bindings: ed.bindings_generation(),
            commands: ed.reg.commands.changes().get(),
            options: (
                crate::option::store::generation(ed),
                b.opts.epoch(),
                v.opts.epoch(),
            ),
            cursor: Some(CursorInputs {
                prefix: super::prefix_arg::armed(ed),
                selection: (v.sels.generation(), v.sels.version()),
                region: v.sels.region,
                version: b.version(),
            }),
        })
    }
}

const EXECUTE: &str = "command.execute";

/// `\<map>` selects the named map and its parents for subsequent `\[command]`s on that line.
pub struct KeyNames<'e> {
    ed: &'e Editor,
    resolver: Option<Resolver<'e, 'e>>,
    documented: FxHashMap<KeymapId, Resolver<'e, 'e>>,
    indexes: FxHashMap<KeymapId, KeyIndex>,
    found: FxHashMap<(Option<KeymapId>, CommandId), Option<KeySeq>>,
    names_only: bool,
}

/// Lower ranks win. Prefer user bindings, then lookup keys, then the order in `usual`.
/// For single-key answers, favour lowercase ASCII letters and digits.
type Rank = (bool, bool, usize, usize, u32, usize, usize, bool, String);

const GUI_NAMES: [&str; 4] = ["RET", "TAB", "ESC", "<backspace>"];

fn rank(place: &Placement, usual: &[&str]) -> Rank {
    let keys = &place.keys;
    let name = keys.to_string();
    // The order in `usual` only breaks ties between built-ins.
    let preference = if place.user {
        0
    } else {
        usual.iter().position(|k| *k == name).unwrap_or(usual.len())
    };
    let mods = keys.keys().iter().map(|k| k.mods().bits().count_ones()).sum();
    let gui = GUI_NAMES.iter().map(|g| name.matches(g).count()).sum();
    let punct = name
        .split(' ')
        .filter(|chord| chord.chars().count() == 1 && chord.chars().all(|c| c.is_ascii_punctuation()))
        .count();
    let unusual = match keys.keys() {
        [key] => !matches!(key.code(), KeyCode::Char(c) if c.is_ascii_lowercase() || c.is_ascii_digit()),
        _ => false,
    };
    (
        !place.user,
        !place.lookup_variant,
        preference,
        keys.keys().len(),
        mods,
        gui,
        punct,
        unusual,
        name,
    )
}

impl<'e> KeyNames<'e> {
    pub fn new(ed: &'e Editor, buffer: BufferId) -> Self {
        Self::with_options(ed, buffer, LookupOpts::default())
    }

    pub fn with_options(ed: &'e Editor, buffer: BufferId, opts: LookupOpts) -> Self {
        Self::with_resolver(ed, Resolver::for_buffer(ed, buffer, opts))
    }

    pub fn in_view(ed: &'e Editor, view: ViewId) -> Self {
        Self::with_resolver(ed, Resolver::for_view(ed, view, None))
    }

    /// Names keys under a read, where script and Rust predicates can run as they do for input.
    pub fn live(rcx: &'e ReadCx<'_>, core: &'e AsyncCx, view: ViewId) -> Self {
        let ed = rcx.editor();
        Self::with_resolver(ed, Resolver::for_view(ed, view, Some((rcx, core))))
    }

    fn with_resolver(ed: &'e Editor, resolver: Option<Resolver<'e, 'e>>) -> Self {
        Self {
            ed,
            resolver,
            documented: FxHashMap::default(),
            indexes: FxHashMap::default(),
            found: FxHashMap::default(),
            names_only: false,
        }
    }

    /// LuaLS stubs outlive the session's bindings, so use command names and omit map markers.
    pub fn names(ed: &'e Editor) -> Self {
        KeyNames {
            names_only: true,
            ..Self::with_resolver(ed, None)
        }
    }

    /// Includes a focused prompt, unlike `doc_buffer`.
    pub fn here(ed: &'e Editor) -> Self {
        ed.focused_frame()
            .and_then(|f| ed.focused_view(f))
            .map_or_else(|| Self::new(ed, doc_buffer(ed)), |view| Self::in_view(ed, view))
    }

    pub fn focused(r: &'e ReadCx<'_>, core: &'e AsyncCx) -> Self {
        let ed = r.editor();
        ed.focused_frame()
            .and_then(|frame| ed.focused_view(frame))
            .map_or_else(|| Self::with_resolver(ed, None), |view| Self::live(r, core, view))
    }

    /// Expand known `\[command]` references and drop known `\<map>` markers.
    pub fn substitute<'t>(&mut self, text: &'t str) -> Cow<'t, str> {
        self.substitute_with(text, String::push_str)
    }

    /// Expands a template for Lua's `string.format`. Percent signs in a key are literal.
    pub fn substitute_format<'t>(&mut self, text: &'t str) -> Cow<'t, str> {
        self.substitute_with(text, |out, key| {
            for ch in key.chars() {
                if ch == '%' {
                    out.push('%');
                }
                out.push(ch);
            }
        })
    }

    fn substitute_with<'t>(&mut self, text: &'t str, write_key: impl Fn(&mut String, &str)) -> Cow<'t, str> {
        const NARROW_KEYS: &str = r"\{buffers.narrow_keys}";
        if !text.contains("\\[") && !text.contains("\\<") && !text.contains(NARROW_KEYS) {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len() + 16);
        let mut map = None;
        let mut rest = text;
        while let Some(at) = rest.find('\\') {
            // A `\<map>` holds to the end of its line.
            if rest[..at].contains('\n') {
                map = None;
            }
            out.push_str(&rest[..at]);
            rest = &rest[at..];
            if let Some(after) = rest.strip_prefix(NARROW_KEYS) {
                let keys = crate::buffer::narrow::Keys::of(self.ed);
                write_key(&mut out, &keys.describe());
                rest = after;
                continue;
            }
            let close = match rest.as_bytes().get(1) {
                Some(b'[') => ']',
                Some(b'<') => '>',
                _ => {
                    out.push('\\');
                    rest = &rest[1..];
                    continue;
                }
            };
            let name = rest[2..]
                .find(close)
                .map(|len| &rest[2..2 + len])
                .filter(|name| !name.is_empty() && !name.contains(char::is_whitespace));
            let Some(name) = name else {
                out.push_str(&rest[..2]);
                rest = &rest[2..];
                continue;
            };
            let known = if close == ']' {
                self.ed.reg.commands.id(name).map(|command| {
                    if self.names_only {
                        // Check the opening backtick in the output because a map marker may have intervened.
                        let quoted = out.ends_with('`') && rest.as_bytes().get(name.len() + 3) == Some(&b'`');
                        if quoted {
                            out.push_str(name);
                        } else {
                            out.push('`');
                            out.push_str(name);
                            out.push('`');
                        }
                    } else {
                        write_key(&mut out, &self.documented_key(map, command, name));
                    }
                })
            } else {
                self.ed.reg.keymaps.id(name).map(|id| map = Some(id))
            };
            if known.is_none() {
                out.push_str(&rest[..name.len() + 3]);
            }
            rest = &rest[name.len() + 3..];
        }
        out.push_str(rest);
        Cow::Owned(out)
    }

    // A guide can describe a picker action while the reader is in a file.
    // Only assume a named condition for a key in an explicitly scoped, inactive map.
    fn documented_key(&mut self, map: Option<KeymapId>, command: CommandId, name: &str) -> String {
        if let Some(map) = map
            && self.bound(Some(map), command).is_none()
            && let Some(key) = self.conditional_key(map, command, name)
        {
            return key.to_string();
        }
        self.command_in(map, command, name)
    }

    fn conditional_key(&self, map: KeymapId, command: CommandId, name: &str) -> Option<KeySeq> {
        let base = self.resolver.as_ref()?;
        if base
            .layers()
            .iter()
            .any(|layer| walk(self.ed, &[layer.keymap]).contains(&map))
        {
            return None;
        }

        // Keep the mode's initial state and overrides ahead of the documented map.
        let layers = self.documented.get(&map)?.layers();
        let maps: SmallVec<[_; 4]> = layers.iter().map(|layer| layer.keymap).collect();

        for entry in bindings(self.ed, map) {
            if let SlotKey::Keys(seq) = entry.at
                && let [key] = seq.keys()
                && let Binding::When(inner, condition) = entry.binding
                && condition.predicate.name().is_some()
                && let Binding::Command(call) = *inner
                && &*call.name == name
                && call.args.is_none()
                && call.prefix.is_none()
                && resolve::command_in_maps(self.ed, &maps, *key) == Some(command)
            {
                return Some(seq);
            }
        }
        None
    }

    /// The effective key, a palette invocation, or the bare command name.
    pub fn key(&mut self, name: &str) -> String {
        match self.ed.reg.commands.id(name) {
            Some(command) => self.command_in(None, command, name),
            None => name.to_owned(),
        }
    }

    pub fn key_in(&mut self, map: &str, name: &str) -> String {
        let map = self.ed.reg.keymaps.id(map);
        match self.ed.reg.commands.id(name) {
            Some(command) => self.command_in(map, command, name),
            None => name.to_owned(),
        }
    }

    pub fn bound_in(&mut self, map: &str, name: &str) -> Option<String> {
        self.bound_sequence_in(map, name).map(|keys| keys.to_string())
    }

    pub fn bound_key(&mut self, name: &str) -> Option<String> {
        self.bound_sequence(name).map(|keys| keys.to_string())
    }

    pub fn bound_sequence(&mut self, name: &str) -> Option<KeySeq> {
        let command = self.ed.reg.commands.id(name)?;
        self.bound(None, command)
    }

    pub fn bound_sequence_in(&mut self, map: &str, name: &str) -> Option<KeySeq> {
        let map = self.ed.reg.keymaps.id(map);
        let command = self.ed.reg.commands.id(name)?;
        self.bound(map, command)
    }

    fn command_in(&mut self, map: Option<KeymapId>, command: CommandId, name: &str) -> String {
        if let Some(keys) = self.bound(map, command) {
            return keys.to_string();
        }
        if name != EXECUTE
            && self.ed.reg.commands.get(command).is_some_and(CommandDef::offered)
            && let Some(execute) = self.ed.reg.commands.id(EXECUTE)
            && let Some(keys) = self.bound(map, execute)
        {
            return format!("{keys} {name}");
        }
        name.to_owned()
    }

    pub fn placements(&mut self, command: CommandId) -> Vec<Placement> {
        self.placements_in(None, command)
    }

    /// Use the name alone for unbound commands. Opening the palette can leave the menu or prompt.
    pub fn hint_in(&mut self, map: &str, name: &str, usual: &[&str]) -> String {
        let Some(id) = self.ed.reg.commands.id(name) else {
            return name.to_owned();
        };
        let places = self.placements_in(self.ed.reg.keymaps.id(map), id);
        Placement::preferred_for_hint(&places, usual).map_or_else(|| name.to_owned(), ToString::to_string)
    }

    fn placements_in(&mut self, map: Option<KeymapId>, command: CommandId) -> Vec<Placement> {
        let Some(base) = self.resolver.as_ref() else {
            return Vec::new();
        };
        let Some(def) = self.ed.reg.commands.get(command) else {
            return Vec::new();
        };
        if def.unavailable.is_some() {
            return Vec::new();
        }
        let r = match map {
            Some(map) => &*self.documented.entry(map).or_insert_with(|| base.for_map(map)),
            None => base,
        };
        let candidates = candidates(self.ed, r, &mut self.indexes, &def.name);
        verified(r, def, candidates)
    }

    fn bound(&mut self, map: Option<KeymapId>, command: CommandId) -> Option<KeySeq> {
        if let Some(found) = self.found.get(&(map, command)) {
            return found.clone();
        }
        let found = Placement::preferred(&self.placements_in(map, command))
            .cloned()
            .or_else(|| self.menu_key(map?, command));
        self.found.insert((map, command), found.clone());
        found
    }

    /// Menu items bind the dispatcher. Only name an item's key if it still reaches
    /// the dispatcher and the menu assigns it unconditionally to this command.
    fn menu_key(&mut self, map: KeymapId, command: CommandId) -> Option<KeySeq> {
        let menu = self.ed.reg.keymaps.get(map)?.name.strip_prefix("menu:")?;
        let spec = crate::menu::engine::spec(self.ed, menu)?;
        let dispatch = self.ed.reg.commands.id("menu.dispatch")?;
        let places = self.placements_in(Some(map), dispatch);
        let def = self.ed.reg.commands.get(command)?;
        if def.unavailable.is_some() {
            return None;
        }
        let name = &def.name;
        for group in &spec.groups {
            for item in &group.suffixes {
                if !item.conditional(group)
                    && matches!(&item.action, crate::menu::SuffixAction::Command(cmd) if cmd == name)
                    && let Some(key) = places.iter().find(|p| p.plain && p.keys.to_string() == *item.key)
                {
                    return Some(key.keys.clone());
                }
            }
        }
        None
    }
}

pub fn error_with_keys(ed: &Editor, err: CmdError) -> CmdError {
    let named = |message: &Arc<str>| match KeyNames::here(ed).substitute(message) {
        Cow::Owned(named) => Some(Arc::from(named)),
        Cow::Borrowed(_) => None,
    };
    match err {
        CmdError::User(message) => CmdError::User(named(&message).unwrap_or(message)),
        CmdError::Failed {
            kind,
            message,
            traceback,
        } => CmdError::Failed {
            kind,
            message: named(&message).unwrap_or(message),
            traceback,
        },
        err => err,
    }
}

pub fn substitute_keys<'t>(ed: &Editor, buffer: BufferId, text: &'t str) -> Cow<'t, str> {
    KeyNames::new(ed, buffer).substitute(text)
}

/// Use the selected window's buffer even when a prompt has focus.
pub fn doc_buffer(ed: &Editor) -> BufferId {
    ed.focused_frame()
        .and_then(|frame| crate::view::ops::selected(ed, frame))
        .and_then(|view| ed.views.get(view))
        .map(|view| view.buffer)
        .or_else(|| ed.buffers.iter().next().map(|(id, _)| id))
        .unwrap_or_default()
}

fn placements(ed: &Editor, resolver: &Resolver<'_, '_>, command: CommandId) -> Vec<Placement> {
    let Some(def) = ed.reg.commands.get(command) else {
        return Vec::new();
    };
    let candidates = candidates(ed, resolver, &mut FxHashMap::default(), &def.name);
    verified(resolver, def, candidates)
}

fn verified(
    resolver: &Resolver<'_, '_>,
    def: &CommandDef,
    mut candidates: Vec<SmallVec<[Key; 4]>>,
) -> Vec<Placement> {
    candidates.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    candidates.dedup();
    let mut out: Vec<Placement> = candidates
        .into_iter()
        .filter_map(|keys| {
            let lookup = resolver.lookup(&keys);
            let source = lookup
                .source
                .filter(|_| lookup.outcome == Outcome::Command(def.id))?;
            let ran = source.effective();
            let Binding::Command(call) = &ran.binding else {
                return None;
            };
            let unscaled = matches!(source.prefix_scale(), None | Some(PrefixScale::Times(1)));
            let plain = unscaled && call.args.is_none();
            let selection_variant = unscaled
                && def.flags.contains(CmdFlags::SELECTION_VARIANT)
                && matches!(call.args.as_deref(), Some([crate::value::Value::Bool(true)]));
            let lookup_variant = unscaled
                && def.flags.contains(CmdFlags::LOOKUP_VARIANT)
                && matches!(call.args.as_deref(), Some([arg]) if arg.as_str() == Some("lookup"));
            Some(Placement {
                keys: KeySeq::Keys(keys),
                layer: source.layer,
                remap: source.remap.as_ref().map(|r| r.found.map),
                class: ran.class,
                user: source.found.class == OwnerClass::User || ran.class == OwnerClass::User,
                plain,
                selection_variant,
                lookup_variant,
                args: call.args.clone(),
            })
        })
        .collect();
    out.sort_by_cached_key(|p| (p.keys.keys().len(), p.keys.to_string()));
    out
}

/// Local maps share global bindings. Index each layer once, allowing remaps across layers.
fn candidates(
    ed: &Editor,
    resolver: &Resolver<'_, '_>,
    indexes: &mut FxHashMap<KeymapId, KeyIndex>,
    name: &str,
) -> Vec<SmallVec<[Key; 4]>> {
    let mut keys = Vec::new();
    let mut sources = SmallVec::<[Arc<str>; 2]>::new();
    for layer in resolver.layers() {
        let index = indexes
            .entry(layer.keymap)
            .or_insert_with(|| KeyIndex::of(ed, layer.keymap));
        index.append_keys(name, &mut keys);
        if let Some(from) = index.remapped_from.get(name) {
            sources.extend(from.iter().cloned());
        }
    }
    for source in sources {
        for layer in resolver.layers() {
            indexes[&layer.keymap].append_keys(&source, &mut keys);
        }
    }
    keys
}

#[derive(Default)]
struct KeyIndex {
    keys: FxHashMap<Arc<str>, Vec<SmallVec<[Key; 4]>>>,
    remapped_from: FxHashMap<Arc<str>, Vec<Arc<str>>>,
}

impl KeyIndex {
    fn of(ed: &Editor, root: KeymapId) -> KeyIndex {
        let mut index = KeyIndex::default();
        for map in walk(ed, &[root]) {
            if let Some(km) = ed.reg.keymaps.get(map) {
                for (&from, slot) in km.remaps() {
                    let Some(def) = ed.reg.commands.get(from) else {
                        continue;
                    };
                    for to in slot.choices().filter_map(|(_, b, _)| command_of(b)) {
                        index
                            .remapped_from
                            .entry(Arc::clone(to))
                            .or_default()
                            .push(Arc::clone(&def.name));
                    }
                }
            }
            index.add(ed, map, &mut SmallVec::new(), &mut Path::new());
        }
        index
    }

    fn add(&mut self, ed: &Editor, map: KeymapId, prefix: &mut SmallVec<[Key; 4]>, path: &mut Path) {
        let Some(km) = ed.reg.keymaps.get(map) else {
            return;
        };
        if path.contains(&map) || prefix.len() >= MAX_KEYS {
            return;
        }
        path.push(map);
        for (&key, slot) in km.bindings() {
            prefix.push(key);
            for (_, binding, _) in slot.choices() {
                let mut inner = binding;
                while let Binding::When(b, _) = inner {
                    inner = b;
                }
                match inner {
                    Binding::Prefix(sub) => {
                        for sub in walk(ed, &[*sub]) {
                            self.add(ed, sub, prefix, path);
                        }
                    }
                    b => {
                        if let Some(name) = command_of(b) {
                            self.keys
                                .entry(Arc::clone(name))
                                .or_default()
                                .push(prefix.clone());
                        }
                    }
                }
            }
            prefix.pop();
        }
        path.pop();
    }

    fn append_keys(&self, name: &str, out: &mut Vec<SmallVec<[Key; 4]>>) {
        if let Some(keys) = self.keys.get(name) {
            out.extend_from_slice(keys);
        }
    }
}

/// The command destination, without evaluating a conditional binding.
pub fn command_of(binding: &Binding) -> Option<&Arc<str>> {
    match binding {
        Binding::Command(call) => Some(&call.name),
        Binding::When(inner, _) => command_of(inner),
        _ => None,
    }
}

pub fn continuations(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, prefix: &[Key]) -> Vec<Lookup> {
    resolve::with_view(rcx, core, view, LookupOpts::default(), |r| {
        let candidates = r.next_keys(prefix);
        let mut found = Vec::new();
        for &key in &candidates {
            let mut keys: SmallVec<[Key; 4]> = SmallVec::from_slice(prefix);
            keys.push(key);
            let mut lookup = r.lookup(&keys);
            let selection = lookup.selects_with_shift(rcx.editor());
            if lookup.extends_selection(rcx.editor()) {
                lookup.keys = KeySeq::Keys(keys.clone());
            }
            if lookup.outcome != Outcome::Undefined {
                found.push(lookup);
            }
            if !selection || key.mods().contains(Mods::SHIFT) {
                continue;
            }
            let shifted = Key::new(key.code(), key.mods() | Mods::SHIFT);
            if candidates.binary_search(&shifted).is_ok() {
                continue;
            }
            keys[prefix.len()] = shifted;
            let mut lookup = r.lookup(&keys);
            if lookup.extends_selection(rcx.editor()) {
                // The resolver records the underlying motion. Hints show the gesture that selects.
                lookup.keys = KeySeq::Keys(keys);
                found.push(lookup);
            }
        }
        found.sort_by(|a, b| a.keys.keys().cmp(b.keys.keys()));
        found
    })
    .unwrap_or_default()
}

/// The terminal keeps explicit chords through the priority where `[t]` always takes the rest.
/// Include conditional chords and omit buffer-dependent layers. During a transient
/// the UI routes every key through the core.
pub fn reserved_chords(ed: &Editor, state: StateId) -> ChordSet {
    let mut layers: SmallVec<[(i32, KeymapId); 4]> = ed
        .reg
        .layers
        .iter()
        .filter(|l| match l.when {
            LayerWhen::Always => true,
            LayerWhen::State(s) => s == state,
            LayerWhen::Mode(_) | LayerWhen::MajorState(..) | LayerWhen::When(_) => false,
        })
        .map(|l| (l.priority, l.keymap))
        .collect();
    layers.extend(ed.reg.states.get(state).map(|s| (priority::STATE, s.keymap)));
    // A stable sort keeps registered layers ahead of the state's map at the same priority.
    layers.sort_by_key(|&(priority, _)| std::cmp::Reverse(priority));
    let mut keys: Vec<Key> = Vec::new();
    let mut floor = None;
    for (priority, map) in layers {
        if floor.is_some_and(|p| priority < p) {
            break;
        }
        for m in walk(ed, &[map]) {
            let bound = ed.reg.keymaps.get(m).into_iter().flat_map(|km| km.bindings());
            keys.extend(bound.map(|(k, _)| *k).filter(|&k| resolve::binds(ed, map, k)));
        }
        if resolve::has_default(ed, map) {
            floor = Some(priority);
        }
    }
    ChordSet::new(keys)
}

pub fn layer_name(ed: &Editor, layer: &Layer) -> Arc<str> {
    match layer.kind {
        LayerKind::Transient(_) => Arc::from("transient"),
        LayerKind::Span => Arc::from("span"),
        LayerKind::Local => Arc::from("local"),
        LayerKind::Registered(i) => ed
            .reg
            .layers
            .get(i)
            .filter(|def| def.keymap == layer.keymap)
            .map_or_else(|| keymap_name(ed, layer.keymap), |def| Arc::clone(&def.name)),
        LayerKind::Override
        | LayerKind::State(_)
        | LayerKind::Cursors
        | LayerKind::Minor(_)
        | LayerKind::Major(_)
        | LayerKind::Global => keymap_name(ed, layer.keymap),
    }
}

/// Escape string arguments so each shortcut hint stays on one line.
pub fn command_text(call: &CommandCall) -> String {
    use crate::value::Value;
    let mut label = call.name.to_string();
    for arg in call.args.iter().flat_map(|args| args.iter()) {
        match arg {
            Value::Str(text) => {
                label.push(' ');
                label.extend(text.chars().flat_map(char::escape_debug));
            }
            Value::Bool(_) | Value::Int(_) | Value::Num(_) => label.push_str(&format!(" {arg:?}")),
            _ => {}
        }
    }
    label
}

pub(super) fn prefix_label(map: &super::Keymap) -> Cow<'_, str> {
    let sentence = crate::help::summary(&map.doc);
    let label = sentence.strip_suffix('.').unwrap_or(&sentence);
    if label.is_empty() {
        Cow::Borrowed(&map.name)
    } else {
        Cow::Owned(crate::redisplay::cut(label, MAX_DESCRIPTION - 1))
    }
}

pub fn binding_text(ed: &Editor, binding: &Binding) -> String {
    match binding {
        Binding::Command(call) => {
            format!(
                "{}{}{}",
                command_text(call),
                scale_text(ed, call.prefix),
                repeat_text(call.repeat)
            )
        }
        Binding::Prefix(id) => ed.reg.keymaps.get(*id).map_or_else(
            || format!("prefix #{}", id.0),
            |map| format!("prefix {}", prefix_label(map)),
        ),
        Binding::Hide => "falls through".to_owned(),
        Binding::Undefined => "undefined".to_owned(),
        Binding::When(inner, condition) => match condition.predicate.name() {
            Some(name) => format!("{} (when {name} holds)", binding_text(ed, inner)),
            None => format!("{} (when its condition holds)", binding_text(ed, inner)),
        },
    }
}

pub fn scale_text(ed: &Editor, scale: Option<PrefixScale>) -> String {
    match scale {
        None | Some(PrefixScale::Times(1)) => String::new(),
        Some(PrefixScale::Times(n)) => format!(" with the prefix argument times {n}"),
        Some(PrefixScale::Universal) => {
            format!(" with one more {}", KeyNames::here(ed).key("prefix.universal"))
        }
    }
}

/// Group keys omit the group here because help lists it separately.
pub fn repeat_text(repeat: Option<Repeat>) -> String {
    match repeat {
        None | Some(Repeat::Group(_)) => String::new(),
        Some(Repeat::Off) => " (no repeat)".to_owned(),
        Some(Repeat::Key { key: None, .. }) => " (repeats)".to_owned(),
        Some(Repeat::Key { key: Some(key), .. }) => format!(" (repeats with {key})"),
    }
}

fn keymap_name(ed: &Editor, map: KeymapId) -> Arc<str> {
    ed.reg
        .keymaps
        .get(map)
        .map_or_else(|| Arc::from(format!("#{}", map.0)), |km| Arc::clone(&km.name))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_base::StateId;
    use ned_display::parse_keys;

    use super::*;
    use crate::keymap::layer::{LayerDef, register};
    use crate::keymap::map::define;
    use crate::keymap::testing::Fixture;
    use crate::modal::state::{self, CursorShape, StateDef, StateKind};

    fn key(s: &str) -> Key {
        parse_keys(s).expect("a key").keys()[0]
    }

    #[test]
    fn command_help_follows_one_inherited_remap_through_merged_prefixes() {
        let mut f = Fixture::new();
        f.commands(&["t.first", "t.save", "t.write", "t.other"]);
        let parent = f.reg(OwnerClass::Base).keymap("parent");
        define(&mut f.reg(OwnerClass::User), "child", None, Some(&[parent])).expect("child map");
        f.key("parent", "<remap> <t.first>", "t.save");
        f.bind(
            OwnerClass::User,
            "parent",
            "<remap> <t.save>",
            Binding::command_with("t.write", [crate::value::Value::Bool(true)]),
        );
        f.key("global", "C-x a", "t.save");
        f.key("global", "C-x b", "t.save");
        f.key("global", "C-x c", "t.first");
        f.key("child", "C-x a", "t.other");
        f.key("child", "C-x d", "t.save");
        let keys = |ed: &Editor| {
            command_bindings(ed, "t.write")
                .into_iter()
                .filter(|b| &*b.map == "child" && matches!(b.at, SlotKey::Keys(KeySeq::Keys(_))))
                .map(|b| (b.at.to_string(), b.class, b.with_args))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(&f.ed),
            [
                ("C-x b".into(), OwnerClass::User, true),
                ("C-x d".into(), OwnerClass::User, true)
            ]
        );
        f.key("global-override", "<remap> <t.save>", "t.other");
        assert!(keys(&f.ed).is_empty());
    }

    #[test]
    fn a_terminal_state_reserves_the_keys_bound_above_its_default() {
        let mut f = Fixture::new();
        f.commands(&[
            "term.send",
            "term.copy",
            "term.leader",
            "term.passthrough",
            "t.below",
        ]);
        let def = StateDef {
            id: StateId(0),
            name: Arc::from("char"),
            place: Arc::from("terminal-input-unused"),
            keymap: KeymapId(0),
            kind: StateKind::Insert,
            cursor: Some(CursorShape::Box),
            indicator: None,
            ime: true,
            on_enter: None,
            on_exit: None,
        };
        let char_state = state::register(&mut f.reg(OwnerClass::Base), def)
            .expect("a state")
            .state;
        let term_char = f.reg(OwnerClass::Base).keymap("terminal-input");
        f.bind(
            OwnerClass::Base,
            "terminal-input",
            "[t]",
            Binding::command("term.send"),
        );
        f.key("terminal-input", "C-s", "term.copy");
        f.key("terminal-input", "M-m SPC", "term.leader");
        f.key("terminal-input", "<f12>", "term.passthrough");
        f.bind(OwnerClass::User, "terminal-input", "C-s", Binding::Hide);
        f.key("terminal-input-unused", "C-q", "t.below");
        let layer = LayerDef {
            name: Arc::from("terminal-input"),
            priority: 950,
            keymap: term_char,
            when: LayerWhen::State(char_state),
            owner: UnitId::default(),
            registered: 0,
        };
        register(&mut f.reg(OwnerClass::Base), layer).expect("a layer");
        let reserved = reserved_chords(&f.ed, char_state);
        assert_eq!(
            reserved.keys(),
            [key("M-m"), key("<f12>")],
            "C-s is hidden, C-q below the default"
        );
        let tied =
            f.ed.reg
                .layers
                .iter()
                .position(|l| l.keymap == term_char)
                .unwrap();
        f.ed.reg.layers[tied].priority = priority::STATE;
        assert!(reserved_chords(&f.ed, char_state).contains(&key("C-q")));
        let normal = state::named(&f.ed, "normal").expect("normal");
        f.key("normal", "x", "t.below");
        assert!(
            reserved_chords(&f.ed, normal).contains(&key("x")),
            "a state without a default"
        );
    }

    #[test]
    fn a_parent_that_hides_a_key_does_not_unreserve_what_a_later_parent_binds() {
        let mut f = Fixture::new();
        f.commands(&["term.send", "term.copy"]);
        let normal = state::named(&f.ed, "normal").expect("normal");
        let (p1, p2) = (
            f.reg(OwnerClass::Base).keymap("p1"),
            f.reg(OwnerClass::Base).keymap("p2"),
        );
        f.bind(OwnerClass::Base, "p1", "C-s", Binding::Hide);
        f.key("p2", "C-s", "term.copy");
        f.bind(OwnerClass::Base, "term", "[t]", Binding::command("term.send"));
        let term = define(&mut f.reg(OwnerClass::Base), "term", None, Some(&[p1, p2]));
        let layer = LayerDef {
            name: Arc::from("term"),
            priority: 950,
            keymap: term.expect("the map"),
            when: LayerWhen::State(normal),
            owner: UnitId::default(),
            registered: 0,
        };
        register(&mut f.reg(OwnerClass::Base), layer).expect("a layer");
        f.enter("normal");
        assert_eq!(f.resolve("C-s"), "term.copy", "the resolver's composed lookup");
        assert_eq!(
            reserved_chords(&f.ed, normal).keys(),
            [key("C-s")],
            "the hide speaks for p1 alone"
        );
    }
}
