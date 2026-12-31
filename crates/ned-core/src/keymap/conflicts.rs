// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Report bindings shadowed by a modal state, assuming their conditions hold.
//! State keys outrank ordinary span and mode bindings so they work the same across buffers.
//! Major modes and span maps use the initial state. Minor modes can change it,
//! so use states observed while the minor is active.

use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ColumnUnit, ItemKey, KeymapId, ModeId, StateId};
use ned_display::{CorePhase, Key, KeySeq};
use ned_text::{HistoryPolicy, SelectionSet, Text};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::describe::binding_text;
use super::layer::{GLOBAL_MAP, OVERRIDE_MAP};
use super::map::{Binding, BoundSlot, PrefixScale};
use super::resolve::{shadowing, walk};
use super::source::{self, Origin, OriginFile};
use crate::buffer::provider::{BufferProvider, Refresh};
use crate::buffer::{BufferFlags, BufferKind, BufferSpec};
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::edit::{Caps, Origin as EditOrigin};
use crate::editor::Editor;
use crate::list::index::{FileRef, Item, ItemKind, ListBehavior, LocPos, Target, Visit};
use crate::list::table::{self, GroupHeader, TableRow};
use crate::list::target::{Flash, visit_resolved, visit_target};
use crate::modal::initial::mode_initial_state;
use crate::mode::ModeKind;
use crate::mode::activate::{self, minor_activations};
use crate::registry::{RegisterError, Registrar};
use crate::view::{DisplayAction, DisplayParams, display_buffer};

pub const CONFLICTS_BUFFER: &str = "Key Conflicts";

pub const CONFLICTS_KIND: &str = "key-conflicts";

#[derive(Clone, Debug)]
pub struct Conflict {
    pub state: StateId,
    /// A state binding can shadow a longer sequence by binding its prefix.
    pub state_keys: KeySeq,
    pub runs: Binding,
    pub state_origin: Option<Origin>,
    pub keys: KeySeq,
    pub map: KeymapId,
    /// Roots inheriting `map` in this state. Empty when `map` is itself a root.
    pub via: SmallVec<[KeymapId; 2]>,
    /// The shadowed command binding, including any condition on its last key.
    pub shadowed: Binding,
    pub origin: Option<Origin>,
    /// Repeat differences appear separately in the list and produce no warning.
    pub repeat_only: bool,
}

#[derive(Default)]
struct SpanMaps {
    maps: FxHashMap<KeymapId, SmallVec<[ModeId; 2]>>,
    added: u64,
}

#[derive(Default)]
struct MinorStates {
    seen: FxHashSet<(ModeId, StateId)>,
    added: u64,
}

fn note_shown_minors(ed: &mut Editor) {
    let mut shown: SmallVec<[(ModeId, StateId); 8]> = SmallVec::new();
    for (_, view) in ed.views.iter() {
        let Some(b) = ed.buffers.get(view.buffer) else {
            continue;
        };
        for (_, minor) in minor_activations(ed, view.buffer) {
            shown.push((minor, b.modal.state));
        }
    }
    let known = ed.ext.get_or_default::<MinorStates>();
    for pair in shown {
        if known.seen.insert(pair) {
            known.added += 1;
        }
    }
}

fn note(ed: &mut Editor, map: KeymapId, mode: ModeId) -> bool {
    let known = ed.ext.get_or_default::<SpanMaps>();
    let modes = known.maps.entry(map).or_default();
    if modes.contains(&mode) {
        return false;
    }
    modes.push(mode);
    known.added += 1;
    true
}

/// Declare the pairing before any buffer opens so conflicts are visible at startup.
/// An unknown mode leaves the map declared without recording a pairing.
pub fn declare_span_map(reg: &mut Registrar<'_>, map: &str, mode: &str) {
    let map = reg.keymap(map);
    let ed = reg.editor();
    if let Some(mode) = crate::mode::named(ed, mode) {
        note(ed, map, mode);
    }
}

pub fn note_span_maps(ed: &mut Editor, buffer: BufferId, maps: &[KeymapId]) {
    let Some(mode) = ed.buffers.get(buffer).map(|b| b.major) else {
        return;
    };
    for &map in maps {
        note(ed, map, mode);
    }
}

struct Leaf {
    keys: SmallVec<[Key; 4]>,
    holder: KeymapId,
    key: Key,
    class: crate::registry::OwnerClass,
    unit: ned_base::UnitId,
    binding: Binding,
}

/// Longer sequences are omitted from the conflict report.
const MAX_KEYS: usize = 6;

/// Follow prefix maps only. The caller visits parents separately.
fn leaves(
    ed: &Editor,
    map: KeymapId,
    prefix: &mut SmallVec<[Key; 4]>,
    path: &mut Vec<KeymapId>,
    out: &mut Vec<Leaf>,
) {
    let Some(km) = ed.reg.keymaps.get(map) else {
        return;
    };
    if path.contains(&map) || prefix.len() >= MAX_KEYS {
        return;
    }
    path.push(map);
    for (&key, slot) in km.bindings() {
        let Some((class, binding, unit)) = slot.classes().next() else {
            continue;
        };
        prefix.push(key);
        match unwrapped(binding) {
            Binding::Prefix(sub) => leaves(ed, *sub, prefix, path, out),
            Binding::Command(_) => out.push(Leaf {
                keys: prefix.clone(),
                holder: map,
                key,
                class,
                unit,
                binding: binding.clone(),
            }),
            Binding::Hide | Binding::Undefined | Binding::When(..) => {}
        }
        prefix.pop();
    }
    path.pop();
}

pub(super) fn unwrapped(binding: &Binding) -> &Binding {
    match binding {
        Binding::When(inner, _) => unwrapped(inner),
        b => b,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Likeness {
    Other,
    RepeatOnly,
    Same,
}

fn likeness(runs: &Binding, shadowed: &Binding) -> Likeness {
    match (unwrapped(runs), unwrapped(shadowed)) {
        (Binding::Command(a), Binding::Command(b))
            if a.name == b.name && a.args == b.args && scale(a.prefix) == scale(b.prefix) =>
        {
            if a.repeat == b.repeat {
                Likeness::Same
            } else {
                Likeness::RepeatOnly
            }
        }
        _ => Likeness::Other,
    }
}

/// A multiplier of one leaves the typed count unchanged, just like an omitted multiplier.
fn scale(prefix: Option<PrefixScale>) -> Option<PrefixScale> {
    prefix.filter(|p| *p != PrefixScale::Times(1))
}

/// Ignore conditions and repeats, but compare arguments and count multipliers.
pub(super) fn same(runs: &Binding, shadowed: &Binding) -> bool {
    likeness(runs, shadowed) != Likeness::Other
}

pub fn conflicts(ed: &Editor) -> Vec<Conflict> {
    let modes = &ed.reg.modes;
    let initial: FxHashMap<ModeId, StateId> = modes
        .iter()
        .filter(|(_, def)| def.kind == ModeKind::Major)
        .map(|(id, _)| (id, mode_initial_state(ed, id)))
        .collect();
    let mut roots: Vec<(KeymapId, SmallVec<[StateId; 4]>)> = Vec::new();
    for (id, def) in modes.iter() {
        if let Some(&state) = initial.get(&id) {
            roots.push((def.keymap, SmallVec::from_slice(&[state])));
        }
    }
    if let Some(minors) = ed.ext.get::<MinorStates>() {
        for &(minor, state) in &minors.seen {
            if let Some(def) = modes.get(minor) {
                roots.push((def.keymap, SmallVec::from_slice(&[state])));
            }
        }
    }
    if let Some(spans) = ed.ext.get::<SpanMaps>() {
        for (&map, shown_in) in &spans.maps {
            let mut states: SmallVec<[StateId; 4]> = SmallVec::new();
            for &mode in shown_in {
                let state = initial
                    .get(&mode)
                    .copied()
                    .unwrap_or_else(|| mode_initial_state(ed, mode));
                if !states.contains(&state) {
                    states.push(state);
                }
            }
            roots.push((map, states));
        }
    }
    let skipped: FxHashSet<KeymapId> = ed
        .reg
        .states
        .iter()
        .map(|(_, def)| def.keymap)
        .chain(ed.reg.keymaps.id(GLOBAL_MAP))
        .chain(ed.reg.keymaps.id(OVERRIDE_MAP))
        .collect();
    // Each (state, map) records the roots that inherit the map, or `None` if the map itself is a root.
    let mut pairs: FxHashMap<(StateId, KeymapId), Option<SmallVec<[KeymapId; 2]>>> = FxHashMap::default();
    for (root, states) in roots {
        for map in walk(ed, &[root]) {
            if skipped.contains(&map) {
                continue;
            }
            for &state in &states {
                let met = pairs.entry((state, map)).or_insert_with(|| Some(SmallVec::new()));
                if map == root {
                    *met = None;
                } else if let Some(via) = met
                    && !via.contains(&root)
                {
                    via.push(root);
                }
            }
        }
    }
    let mut leaves_of: FxHashMap<KeymapId, Vec<Leaf>> = FxHashMap::default();
    let mut out = Vec::new();
    for ((state, map), via) in pairs {
        let mut via = via.unwrap_or_default();
        via.sort_by_cached_key(|&m| map_name(ed, m));
        let Some(state_map) = ed.reg.states.get(state).map(|def| def.keymap) else {
            continue;
        };
        let leaves = leaves_of.entry(map).or_insert_with(|| {
            let mut found = Vec::new();
            leaves(ed, map, &mut SmallVec::new(), &mut Vec::new(), &mut found);
            found
        });
        for leaf in leaves.iter() {
            let Some((found, at)) = shadowing(ed, state_map, &leaf.keys) else {
                continue;
            };
            let likeness = likeness(&found.binding, &leaf.binding);
            if likeness == Likeness::Same {
                continue;
            }
            out.push(Conflict {
                state,
                state_keys: KeySeq::Keys(leaf.keys[..=at].iter().copied().collect()),
                state_origin: source::origin(
                    ed,
                    found.map,
                    BoundSlot::Key(leaf.keys[at]),
                    found.class,
                    found.unit,
                ),
                runs: found.binding,
                keys: KeySeq::Keys(leaf.keys.clone()),
                map,
                via: via.clone(),
                shadowed: leaf.binding.clone(),
                origin: source::origin(ed, leaf.holder, BoundSlot::Key(leaf.key), leaf.class, leaf.unit),
                repeat_only: likeness == Likeness::RepeatOnly,
            });
        }
    }
    let state_name = |s: StateId| ed.reg.states.name_of(s).cloned().unwrap_or_default();
    out.sort_by_cached_key(|c| {
        (
            c.repeat_only,
            state_name(c.state),
            c.keys.to_string(),
            map_name(ed, c.map),
        )
    });
    out
}

fn state_map_name(ed: &Editor, state: StateId) -> Arc<str> {
    ed.reg
        .states
        .get(state)
        .and_then(|def| ed.reg.keymaps.name_of(def.keymap).cloned())
        .unwrap_or_default()
}

fn map_name(ed: &Editor, map: KeymapId) -> Arc<str> {
    ed.reg.keymaps.name_of(map).cloned().unwrap_or_default()
}

fn place_name(ed: &Editor, c: &Conflict) -> String {
    let map = map_name(ed, c.map);
    if c.via.is_empty() {
        return map.to_string();
    }
    let via: Vec<Arc<str>> = c.via.iter().map(|&m| map_name(ed, m)).collect();
    format!("{map} (via {})", via.join(", "))
}

/// A report line's state key: the state, its keys and what it binds them to.
type LineHead = (StateId, String, String);

/// What a state key shadows: a binding, and where it is met.
type Shadowed = (String, Vec<String>);

pub fn message_lines(ed: &Editor, found: &[&Conflict]) -> Vec<String> {
    let mut lines: Vec<(LineHead, Vec<Shadowed>)> = Vec::new();
    for c in found.iter().filter(|c| !c.repeat_only) {
        let head = (c.state, c.state_keys.to_string(), binding_text(ed, &c.runs));
        let at = match lines.iter().position(|(h, _)| *h == head) {
            Some(at) => at,
            None => {
                lines.push((head, Vec::new()));
                lines.len() - 1
            }
        };
        let mut what = binding_text(ed, unwrapped(&c.shadowed));
        if c.keys != c.state_keys {
            let _ = write!(what, " on {}", c.keys);
        }
        let shadows = &mut lines[at].1;
        let map = place_name(ed, c);
        match shadows.iter_mut().find(|(w, _)| *w == what) {
            Some((_, maps)) if !maps.contains(&map) => maps.push(map),
            Some(_) => {}
            None => shadows.push((what, vec![map])),
        }
    }
    lines
        .into_iter()
        .map(|((state, keys, runs), shadows)| {
            let shadows: Vec<String> = shadows
                .into_iter()
                .map(|(what, maps)| format!("{what} in {}", maps.join(", ")))
                .collect();
            format!(
                "[ned][warning] {} {keys} ({runs}) shadows {}",
                state_map_name(ed, state),
                shadows.join("; ")
            )
        })
        .collect()
}

#[derive(Default)]
struct Reported {
    seen: Option<(u64, u64, u64)>,
    said: FxHashSet<(StateId, KeySeq, KeymapId)>,
    missing: FxHashSet<&'static str>,
}

/// Check the finished maps, so replacing a key in two steps produces no warning in between.
fn warn_missing_quit(ed: &mut Editor) {
    if !ed.units.iter().any(|(id, _)| super::sets::is_core_unit(ed, id)) {
        return;
    }
    let mut missing = Vec::new();
    for (map, command) in [(GLOBAL_MAP, "keyboard.quit_dwim"), ("prompt", "prompt.abort")] {
        if ed
            .ext
            .get::<Reported>()
            .is_some_and(|r| r.missing.contains(command))
            || ed
                .reg
                .keymaps
                .id(map)
                .is_some_and(|id| super::describe::has_key(ed, id, command))
        {
            continue;
        }
        ed.ext.get_or_default::<Reported>().missing.insert(command);
        missing.push(format!("No key for {command} in {map}."));
    }
    if !missing.is_empty() {
        ed.message(format!(
            "[ned][warning] {} Bind with ned.keys.set(map, key, command).",
            missing.join(" ")
        ));
    }
}

fn report_step(cx: &mut Cx<'_>) {
    report(cx.editor());
}

fn report(ed: &mut Editor) {
    note_shown_minors(ed);
    // `init.lua` can resolve a conflict in the scheme, but a warning already in `Messages` stays there.
    if ed.phase() != CorePhase::Running {
        return;
    }
    let now = (
        ed.bindings_generation(),
        ed.ext.get::<SpanMaps>().map_or(0, |s| s.added),
        ed.ext.get::<MinorStates>().map_or(0, |s| s.added),
    );
    let seen = ed.ext.get::<Reported>().and_then(|r| r.seen);
    if seen == Some(now) {
        return;
    }
    if seen.is_none_or(|old| old.0 != now.0) {
        warn_missing_quit(ed);
    }
    let found = conflicts(ed);
    let reported = ed.ext.get_or_default::<Reported>();
    reported.seen = Some(now);
    let fresh: Vec<&Conflict> = found
        .iter()
        .filter(|c| !c.repeat_only && reported.said.insert((c.state, c.keys.clone(), c.map)))
        .collect();
    if fresh.is_empty() {
        return;
    }
    let lines = message_lines(ed, &fresh);
    for line in lines {
        ed.messages.push(line);
    }
}

fn render(ed: &Editor, grouped: bool) -> (String, Vec<(std::ops::Range<usize>, Item)>) {
    let found = conflicts(ed);
    if found.is_empty() {
        return (
            String::from("No modal-state key shadows a context binding.\n"),
            Vec::new(),
        );
    }
    let mut text = String::new();
    let mut items = Vec::new();
    let mut group: Option<(bool, StateId)> = None;
    for (i, c) in found.iter().enumerate() {
        let start = text.len();
        let state = state_map_name(ed, c.state);
        let title = format!("{}  {}", c.state_keys, binding_text(ed, &c.runs));
        let map = place_name(ed, c);
        let mut detail = if c.repeat_only {
            format!("repeats differently from {}", binding_text(ed, &c.shadowed))
        } else {
            format!("shadows {}", binding_text(ed, &c.shadowed))
        };
        if c.keys != c.state_keys {
            let _ = write!(detail, " on {}", c.keys);
        }
        let _ = write!(detail, " in {map}");
        if let Some(origin) = &c.origin {
            let _ = write!(detail, ", set in {origin}");
        }
        let place = c
            .state_origin
            .as_ref()
            .map_or_else(|| state.to_string(), |o| format!("{state}  {o}"));
        let _ = writeln!(text, "{title}  {detail}  {place}");
        let key = (c.repeat_only, c.state);
        let header = (grouped && group != Some(key)).then(|| GroupHeader {
            title: if c.repeat_only {
                Arc::from(format!("{state} (repeat differences only)"))
            } else {
                Arc::clone(&state)
            },
            rows: found[i..]
                .iter()
                .take_while(|o| (o.repeat_only, o.state) == key)
                .count(),
            after_another: group.is_some(),
        });
        group = Some(key);
        let row = TableRow {
            title: 0..title.len(),
            detail: Some(Arc::from(detail)),
            columns: Some(Arc::from(place)),
            group: header,
            ..TableRow::default()
        };
        let mut item = Item::new(ItemKind::Entry).with_payload(Arc::new(row));
        if let Some(target) = c
            .state_origin
            .as_ref()
            .or(c.origin.as_ref())
            .and_then(|o| target(ed, o))
        {
            item = item.with_target(target);
        }
        items.push((start..text.len() - 1, item));
    }
    (text, items)
}

const SHIPPED_KIND: &str = "shipped-lua";

fn target(ed: &Editor, origin: &Origin) -> Option<Target> {
    let at = LocPos::LineCol {
        line: origin.line.max(1),
        col: 0,
        unit: ColumnUnit::Byte,
    };
    Some(match source::origin_file(ed, origin)? {
        OriginFile::Disk(path) => Target::Location {
            file: FileRef::Path(path),
            at,
            end: None,
        },
        OriginFile::Shipped { path, text } => Target::Custom(Arc::new(Shipped { path, text, at })),
    })
}

struct Shipped {
    path: Arc<str>,
    text: &'static str,
    at: LocPos,
}

struct ConflictsBehavior;

impl ListBehavior for ConflictsBehavior {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            match cx.update(|cx| shipped_to_buffer(cx, buf, item))?? {
                Some(target) => visit_resolved(&cx, buf, target, how, Flash::Locations).await,
                None => visit_target(&cx, buf, item, how).await,
            }
        })
    }
}

/// Resolve shipped text on each visit because its read-only buffer may have been killed.
fn shipped_to_buffer(cx: &mut Cx<'_>, buf: BufferId, item: ItemKey) -> Result<Option<Target>, CmdError> {
    let ed = cx.editor();
    let Some(Target::Custom(payload)) = ed
        .buffers
        .get(buf)
        .and_then(|b| b.items.get(item))
        .and_then(|i| i.target.clone())
    else {
        return Ok(None);
    };
    let Some(shipped) = payload.downcast_ref::<Shipped>() else {
        return Ok(None);
    };
    let file = match ed.buffers.find(SHIPPED_KIND, &shipped.path) {
        Some(b) => b,
        None => {
            let b = ed.create_buffer(BufferSpec {
                text: Text::from(shipped.text),
                history: HistoryPolicy::None,
                flags: BufferFlags::READ_ONLY,
                ..BufferSpec::new(&shipped.path, BufferKind::Special).tool(SHIPPED_KIND)
            });
            if let Some(lua) = crate::mode::named(cx.editor(), "lua") {
                activate::set_major(cx, b, lua)?;
            }
            b
        }
    };
    Ok(Some(Target::Location {
        file: FileRef::Buffer(file),
        at: shipped.at,
        end: None,
    }))
}

fn fill(cx: &mut Cx<'_>, buf: BufferId) -> CmdResult {
    let ed = cx.editor();
    let (text, items) = render(ed, table::grouped(ed, buf));
    ed.flush(buf);
    let len = ed.buffers.get(buf).map_or(0, |b| b.text().len());
    cx.edit_with(buf, EditOrigin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(0..len, &text))
        .map_err(|e| CmdError::user(e.to_string()))?;
    let ed = cx.editor();
    ed.flush(buf);
    let buffer = ed
        .buffers
        .get_mut(buf)
        .ok_or_else(|| CmdError::user("The conflicts list was killed"))?;
    buffer.derived().items.replace_all(items);
    table::show(ed, buf);
    Ok(())
}

struct ConflictsProvider;

impl BufferProvider for ConflictsProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move { cx.update(|cx| fill(cx, buf))? })
    }

    fn describe(&self) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("the key conflicts")
    }
}

fn list(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let buf = match ed.singleton(CONFLICTS_KIND) {
        Some(b) => b,
        None => {
            let b = ed.create_singleton(BufferSpec {
                history: HistoryPolicy::None,
                flags: BufferFlags::READ_ONLY,
                ..BufferSpec::new(CONFLICTS_BUFFER, BufferKind::Special).tool(CONFLICTS_KIND)
            });
            if let Some(buffer) = ed.buffers.get_mut(b) {
                buffer.provider = Some(Rc::new(ConflictsProvider));
                buffer.items.behavior = Some(Rc::new(ConflictsBehavior));
            }
            if let Some(list) = crate::mode::named(ed, "list") {
                activate::set_major(cx, b, list)?;
            }
            b
        }
    };
    fill(cx, buf)?;
    let params = DisplayParams {
        select: true,
        ..DisplayParams::PLAIN
    };
    let view = display_buffer(cx, buf, DisplayAction::Other, params)
        .ok_or_else(|| CmdError::user("No window to show the key conflicts in"))?;
    if let Some(v) = cx.editor().views.get_mut(view) {
        v.sels = SelectionSet::new(0);
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::session::restore::register_singleton(reg, CONFLICTS_KIND);
    reg.command(CommandDef::anywhere(
        "keys.conflicts",
        "List the keys a modal state binds that shadow a context's binding (a section's, a mode's or a minor \
         mode's map) in the buffers that start in that state, with where each binding is set; \
         `\\<list>\\[list.visit]` on a row opens the line that sets the state's key.",
        Handler::Sync(list),
    ))?;
    reg.background("keys.conflicts", report_step);
    Ok(())
}
