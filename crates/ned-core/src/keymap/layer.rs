// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keymap layers, highest priority first.
//! At equal priority, newest activation wins. Registered layers precede built-ins
//! activated at the same time. `multiple-cursors` always wins at minor priority.

use std::sync::Arc;

use ned_base::{BufferId, KeymapId, ModeId, StateId, UnitId, ViewId};
use smallvec::SmallVec;

use super::Engine;
use super::map::Predicate;
use super::transient::TransientId;
use crate::buffer::{Buffer, BufferKind};
use crate::editor::Editor;
use crate::list::editable;
use crate::modal::state::StateKind;
use crate::mode::activate::{major_activation, minor_activations};
use crate::mode::def::derived_p;
use crate::option::{OptValue, opt, store};
use crate::registry::{RegisterError, Registrar};

crate::declare_options! {
    /// Use the major mode's keymap (layer 500). Disabling it skips the entire major mode chain.
    /// Prompt maps and a span's `local_map` still apply.
    pub MODE_MAP: bool = "keys.mode_map", default true, scopes MODE | BUFFER;
}

pub mod priority {
    pub const TRANSIENT: i32 = 1000;
    pub const TERMINAL_CHAR: i32 = 950;
    pub const OVERRIDE: i32 = 900;
    /// Overwrite fields take typing keys before the modal state can treat them as commands.
    pub const FIELD: i32 = 850;
    pub const TERMINAL_COPY: i32 = 810;
    pub const STATE: i32 = 800;
    pub const SPAN: i32 = 750;
    pub const MINOR: i32 = 600;
    pub const MAJOR: i32 = 500;
    pub const GLOBAL: i32 = 100;
}

pub const GLOBAL_MAP: &str = "global";

pub const OVERRIDE_MAP: &str = "global-override";

pub const CURSORS_MAP: &str = "multiple-cursors";

/// Layers known without a live view, and how many of them outrank `map`. For a
/// major mode, use the state a newly opened buffer would have.
pub(super) fn inactive_maps(ed: &Editor, map: KeymapId) -> (super::resolve::Cursor, usize) {
    let mut maps = super::resolve::Cursor::new();
    if !super::resolve::is_prompt_map(ed, map) {
        maps.extend(ed.reg.keymaps.id(OVERRIDE_MAP).filter(|&id| id != map));
    }
    maps.extend(initial_layers(ed, map).into_iter().map(|layer| layer.keymap));
    let above = maps.len();
    maps.push(map);
    maps.extend(ed.reg.keymaps.id(GLOBAL_MAP).filter(|&id| id != map));
    (maps, above)
}

pub(super) fn initial_layers(ed: &Editor, map: KeymapId) -> Layers {
    let mut layers = Layers::new();
    let Some((mode, _)) = ed.reg.modes.iter().find(|(_, m)| m.keymap == map && m.is_major()) else {
        return layers;
    };
    let state = crate::modal::initial::mode_initial_state(ed, mode);
    let Some(def) = ed.reg.states.get(state) else {
        return layers;
    };
    // Mode-specific bindings can outrank the state map even on the first visit.
    for (i, layer) in ed.reg.layers.iter().enumerate() {
        if layer.priority <= priority::MAJOR {
            break;
        }
        let active = match layer.when {
            LayerWhen::MajorState(m, kind) => mode == m && def.kind == kind,
            LayerWhen::Mode(m) => derived_p(&ed.reg.modes, mode, m),
            _ => false,
        };
        if active {
            layers.push(Layer {
                keymap: layer.keymap,
                kind: LayerKind::Registered(i),
                priority: layer.priority,
            });
        }
    }
    layers.push(Layer {
        keymap: def.keymap,
        kind: LayerKind::State(state),
        priority: priority::STATE,
    });
    layers.sort_by_key(|layer| std::cmp::Reverse(layer.priority));
    layers
}

#[derive(Clone, Debug)]
pub enum LayerWhen {
    Always,
    State(StateId),
    /// Includes ancestors of the major mode and active minors.
    Mode(ModeId),
    /// An exact major mode in a particular kind of modal state.
    MajorState(ModeId, StateKind),
    /// Evaluated on every key.
    When(Predicate),
}

#[derive(Clone, Debug)]
pub struct LayerDef {
    pub name: Arc<str>,
    pub priority: i32,
    pub keymap: KeymapId,
    pub when: LayerWhen,
    pub owner: UnitId,
    /// Registration time on the shared activation clock.
    pub registered: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerKind {
    Transient(TransientId),
    /// The registered layer at this index of `Registry::layers`.
    Registered(usize),
    Span,
    Override,
    State(StateId),
    Cursors,
    Minor(ModeId),
    /// An edit session's map, a span `local_map` or a prompt's local map, in place of the major chain.
    Local,
    Major(ModeId),
    Global,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layer {
    pub priority: i32,
    pub kind: LayerKind,
    pub keymap: KeymapId,
}

pub type Layers = SmallVec<[Layer; 16]>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct BuiltinMaps {
    pub(crate) global: KeymapId,
    pub(crate) override_map: KeymapId,
    pub(crate) cursors: KeymapId,
}

impl BuiltinMaps {
    fn by_name(ed: &Editor) -> Option<BuiltinMaps> {
        Some(BuiltinMaps {
            global: ed.reg.keymaps.id(GLOBAL_MAP)?,
            override_map: ed.reg.keymaps.id(OVERRIDE_MAP)?,
            cursors: ed.reg.keymaps.id(CURSORS_MAP)?,
        })
    }
}

pub fn register(reg: &mut Registrar<'_>, mut def: LayerDef) -> Result<(), RegisterError> {
    if def.priority >= priority::TRANSIENT {
        return Err(RegisterError::Invalid(Arc::from(format!(
            "layer `{}`: priority {} is the transients' (registered layers stay below {})",
            def.name,
            def.priority,
            priority::TRANSIENT
        ))));
    }
    let ed = reg.editor();
    if ed.reg.layers.iter().any(|l| l.name == def.name) {
        return Err(RegisterError::Duplicate {
            what: "layer",
            name: def.name,
        });
    }
    def.owner = reg.unit();
    def.registered = crate::mode::activate::next_activation(reg.editor());
    let (name, owner) = (Arc::clone(&def.name), def.owner);
    let layers = &mut reg.editor().reg.layers;
    // Newest first among equal priorities so the newest activation wins a tie.
    let at = layers.partition_point(|l| l.priority > def.priority);
    layers.insert(at, def);
    reg.record(move |cx| {
        unregister(cx.editor(), &name, owner);
    });
    reg.editor().bindings_changed();
    Ok(())
}

pub fn unregister(ed: &mut Editor, name: &str, owner: UnitId) -> bool {
    let layers = &mut ed.reg.layers;
    let Some(at) = layers.iter().position(|l| &*l.name == name && l.owner == owner) else {
        return false;
    };
    layers.remove(at);
    ed.bindings_changed();
    true
}

#[derive(Clone, Copy)]
pub(crate) struct Where<'a> {
    pub(crate) ed: &'a Editor,
    pub(crate) view: Option<ViewId>,
    pub(crate) buffer: &'a Buffer,
    pub(crate) engine: Option<&'a Engine>,
}

impl<'a> Where<'a> {
    pub(crate) fn of(ed: &'a Editor, view: ViewId) -> Option<Where<'a>> {
        let buffer = ed.buffers.get(ed.views.get(view)?.buffer)?;
        Some(Where {
            ed,
            view: Some(view),
            buffer,
            engine: Engine::of(ed),
        })
    }

    pub(crate) fn of_buffer(ed: &'a Editor, buffer: BufferId) -> Option<Where<'a>> {
        Some(Where {
            ed,
            view: ed.view_showing(buffer),
            buffer: ed.buffers.get(buffer)?,
            engine: Engine::of(ed),
        })
    }

    pub(crate) fn buffer_id(&self) -> BufferId {
        self.buffer.id
    }
}

/// An explicit `documented` map participates even when its layer is inactive.
pub(crate) fn active(
    at: &Where<'_>,
    documented: Option<KeymapId>,
    holds: &mut dyn FnMut(&Predicate) -> Result<bool, ()>,
) -> Result<Layers, ()> {
    let ed = at.ed;
    let minors = minor_activations(ed, at.buffer.id);
    let mut out = Out {
        at,
        documented,
        minor_ids: minors.iter().map(|&(_, m)| m).collect(),
        minors,
        holds,
        registered: ed.reg.layers.iter().enumerate().peekable(),
        layers: Layers::new(),
    };
    for (id, keymap) in at
        .engine
        .map(|e| e.transients.taking_keys(ed, at.view))
        .unwrap_or_default()
    {
        out.push(priority::TRANSIENT, LayerKind::Transient(id), keymap);
    }
    let Some(maps) = at
        .engine
        .and_then(|e| e.maps)
        .or_else(|| BuiltinMaps::by_name(ed))
    else {
        out.rest()?;
        return Ok(out.layers);
    };
    let span = span_props(at);

    // Zero makes built-ins without their own activation older than any registered layer.
    let mut level = Builtins::new();
    if override_applies(ed, at.buffer) {
        level.push((0, LayerKind::Override, maps.override_map));
    }
    out.level(priority::OVERRIDE, level)?;

    // An edited list's field reads its keys above the state; any other span keymap below it.
    let (field, span_map) = match span.and_then(|(keymap, _)| keymap) {
        Some(map) if editable::is_field_map(ed, at.buffer, map) => (Some(map), None),
        other => (None, other),
    };
    let mut level = Builtins::new();
    if let Some(keymap) = field {
        level.push((0, LayerKind::Span, keymap));
    }
    out.level(priority::FIELD, level)?;

    let mut level = Builtins::new();
    let state = at.buffer.modal.state;
    if let Some(def) = ed.reg.states.get(state) {
        level.push((at.buffer.modal.entered, LayerKind::State(state), def.keymap));
    }
    out.level(priority::STATE, level)?;

    let mut level = Builtins::new();
    if let Some(keymap) = span_map {
        level.push((0, LayerKind::Span, keymap));
    }
    out.level(priority::SPAN, level)?;

    let mut level = Builtins::new();
    if at
        .view
        .and_then(|v| ed.views.get(v))
        .is_some_and(|v| v.sels.len() > 1)
        && can_bind(ed, maps.cursors)
    {
        // `multiple-cursors` comes before every minor.
        level.push((u64::MAX, LayerKind::Cursors, maps.cursors));
    }
    let editing = editable::is_editing(ed, at.buffer.id);
    let yielding = if editing { editable::yielding(ed) } else { &[] };
    for &(since, mode) in &out.minors {
        if let Some(def) = ed.reg.modes.get(mode)
            && !yielding.contains(&mode)
            && can_bind(ed, def.keymap)
        {
            level.push((since, LayerKind::Minor(mode), def.keymap));
        }
    }
    out.level(priority::MINOR, level)?;

    let mut level = Builtins::new();
    let edit_map = editable::edit_map(ed, at.buffer.id);
    match major_layer(at, span.and_then(|(_, local)| local), edit_map) {
        Some(MajorLayer::Local(keymap)) => level.push((0, LayerKind::Local, keymap)),
        Some(MajorLayer::Chain(major, keymap)) => {
            let set = major_activation(ed, at.buffer.id);
            level.push((set, LayerKind::Major(major), keymap));
        }
        Some(MajorLayer::Off(_)) | None => {}
    }
    out.level(priority::MAJOR, level)?;

    out.level(
        priority::GLOBAL,
        Builtins::from_buf([(0, LayerKind::Global, maps.global)]),
    )?;
    out.rest()?;
    Ok(out.layers)
}

enum MajorLayer {
    Local(KeymapId),
    Chain(ModeId, KeymapId),
    Off(ModeId),
}

fn major_layer(
    at: &Where<'_>,
    span_local: Option<KeymapId>,
    edit_map: Option<KeymapId>,
) -> Option<MajorLayer> {
    if let Some(keymap) = edit_map.or(span_local).or_else(|| prompt_map(at.ed, at.buffer)) {
        return Some(MajorLayer::Local(keymap));
    }
    let major = at.buffer.major;
    let def = at.ed.reg.modes.get(major)?;
    Some(if mode_map(at) {
        MajorLayer::Chain(major, def.keymap)
    } else {
        MajorLayer::Off(major)
    })
}

/// A local map replaces the major chain regardless of `MODE_MAP`.
pub(crate) fn major_off(ed: &Editor, view: ViewId) -> Option<ModeId> {
    let at = Where::of(ed, view)?;
    let edit_map = editable::edit_map(ed, at.buffer.id);
    match major_layer(&at, span_props(&at).and_then(|(_, local)| local), edit_map)? {
        MajorLayer::Off(mode) => Some(mode),
        MajorLayer::Local(_) | MajorLayer::Chain(..) => None,
    }
}

fn mode_map(at: &Where<'_>) -> bool {
    if let Some(view) = at.view {
        return opt(at.ed, MODE_MAP, at.buffer.id, view);
    }
    let Some(id) = at.ed.reg.options.id(MODE_MAP.name) else {
        return (MODE_MAP.default)();
    };
    bool::from_value(&store::value(at.ed, id, Some(at.buffer.id), None)).unwrap_or_else(MODE_MAP.default)
}

type Builtins = SmallVec<[(u64, LayerKind, KeymapId); 1]>;

struct Out<'a, 'w, 'h> {
    at: &'a Where<'w>,
    documented: Option<KeymapId>,
    minors: SmallVec<[(u64, ModeId); 8]>,
    minor_ids: SmallVec<[ModeId; 8]>,
    holds: &'h mut dyn FnMut(&Predicate) -> Result<bool, ()>,
    registered: std::iter::Peekable<std::iter::Enumerate<std::slice::Iter<'a, LayerDef>>>,
    layers: Layers,
}

impl Out<'_, '_, '_> {
    fn push(&mut self, priority: i32, kind: LayerKind, keymap: KeymapId) {
        self.layers.push(Layer {
            priority,
            kind,
            keymap,
        });
    }

    fn registered_above(&mut self, floor: i32) -> Result<(), ()> {
        while let Some(level) = self
            .registered
            .peek()
            .map(|(_, def)| def.priority)
            .filter(|&p| p > floor)
        {
            self.level(level, Builtins::new())?;
        }
        Ok(())
    }

    fn rest(&mut self) -> Result<(), ()> {
        while let Some(level) = self.registered.peek().map(|(_, def)| def.priority) {
            self.level(level, Builtins::new())?;
        }
        Ok(())
    }

    fn level(&mut self, level: i32, builtins: Builtins) -> Result<(), ()> {
        self.registered_above(level)?;
        let mut placed: SmallVec<[(u64, bool, LayerKind, KeymapId); 8]> = builtins
            .into_iter()
            .map(|(since, kind, keymap)| (since, false, kind, keymap))
            .collect();
        while let Some((i, def)) = self.registered.next_if(|(_, def)| def.priority == level) {
            if self.documented == Some(def.keymap)
                || layer_holds(self.at, &self.minor_ids, &def.when, self.holds)?
            {
                let since = activation(self.at, &self.minors, def);
                placed.push((since, true, LayerKind::Registered(i), def.keymap));
            }
        }
        // Stable: built-in layers activated together keep their order (the minors', newest first).
        placed.sort_by_key(|&(since, registered, ..)| std::cmp::Reverse((since, registered)));
        for (_, _, kind, keymap) in placed {
            self.push(level, kind, keymap);
        }
        Ok(())
    }
}

fn activation(at: &Where<'_>, minors: &[(u64, ModeId)], def: &LayerDef) -> u64 {
    let condition = match &def.when {
        LayerWhen::State(_) | LayerWhen::MajorState(..) => at.buffer.modal.entered,
        LayerWhen::Mode(mode) => minors
            .iter()
            .find(|(_, m)| m == mode)
            .map_or_else(|| major_activation(at.ed, at.buffer.id), |&(since, _)| since),
        LayerWhen::Always | LayerWhen::When(_) => 0,
    };
    def.registered.max(condition)
}

/// During list edits, hide browsing keymaps so typing edits a field or fails as read-only.
fn span_props(at: &Where<'_>) -> Option<(Option<KeymapId>, Option<KeymapId>)> {
    let head = at.ed.views.get(at.view?)?.sels.primary().head;
    let props = at.buffer.spans().at(head)?;
    let keymap = props
        .keymap
        .filter(|&map| !editable::hides_span_keymap(at.ed, at.buffer, map));
    (keymap.is_some() || props.local_map.is_some()).then_some((keymap, props.local_map))
}

fn prompt_map(ed: &Editor, buffer: &Buffer) -> Option<KeymapId> {
    match buffer.kind {
        BufferKind::Prompt(_) => crate::prompt::buffer::local_map(ed, buffer.id),
        _ => None,
    }
}

/// Leave prompt input and keys sent to a terminal program alone.
fn override_applies(ed: &Editor, buffer: &Buffer) -> bool {
    match buffer.kind {
        BufferKind::Prompt(_) => false,
        BufferKind::Terminal(_) => ed
            .reg
            .states
            .get(buffer.modal.state)
            .is_none_or(|s| s.kind == StateKind::Command),
        _ => true,
    }
}

fn layer_holds(
    at: &Where<'_>,
    minors: &[ModeId],
    when: &LayerWhen,
    holds: &mut dyn FnMut(&Predicate) -> Result<bool, ()>,
) -> Result<bool, ()> {
    Ok(match when {
        LayerWhen::Always => true,
        LayerWhen::State(state) => at.buffer.modal.state == *state,
        LayerWhen::Mode(mode) => derived_p(&at.ed.reg.modes, at.buffer.major, *mode) || minors.contains(mode),
        LayerWhen::MajorState(mode, kind) => {
            let state = at.ed.reg.states.get(at.buffer.modal.state);
            at.buffer.major == *mode && state.is_some_and(|s| s.kind == *kind)
        }
        LayerWhen::When(predicate) => holds(predicate)?,
    })
}

fn can_bind(ed: &Editor, keymap: KeymapId) -> bool {
    ed.reg
        .keymaps
        .get(keymap)
        .is_some_and(|km| !km.is_empty() || !km.parents.is_empty())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let maps = BuiltinMaps {
        global: reg.keymap(GLOBAL_MAP),
        override_map: reg.keymap(OVERRIDE_MAP),
        cursors: reg.keymap(CURSORS_MAP),
    };
    Engine::of_mut(reg.editor()).maps = Some(maps);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::testing::Fixture;
    use crate::registry::OwnerClass;

    fn layer(name: &str, priority: i32, keymap: KeymapId) -> LayerDef {
        LayerDef {
            name: Arc::from(name),
            priority,
            keymap,
            when: LayerWhen::Always,
            owner: UnitId::default(),
            registered: 0,
        }
    }

    #[test]
    fn registered_layers_stay_ordered_and_only_their_owner_removes_them() {
        let mut f = Fixture::new();
        f.commands(&["t.state", "t.old", "t.new", "t.above"]);
        f.enter("normal");
        f.key("normal", "a", "t.state");
        for (name, priority) in [
            ("low", 300),
            ("high", 850),
            ("mid", priority::STATE),
            ("mid2", priority::STATE),
        ] {
            let map = f.reg(OwnerClass::Base).keymap(name);
            register(&mut f.reg(OwnerClass::Base), layer(name, priority, map)).expect("a layer");
        }
        for (map, command) in [("mid", "t.old"), ("mid2", "t.new")] {
            f.key(map, "a", command);
            f.key(map, "b", command);
        }
        f.key("high", "b", "t.above");
        assert_eq!(f.resolve("a"), "t.new", "newest activation wins the tie");
        assert_eq!(f.resolve("b"), "t.above", "priority wins over age");
        let ours = ["low", "high", "mid", "mid2"];
        let names: Vec<&str> =
            f.ed.reg
                .layers
                .iter()
                .map(|l| &*l.name)
                .filter(|name| ours.contains(name))
                .collect();
        assert_eq!(
            names,
            ["high", "mid2", "mid", "low"],
            "by priority, the newest first"
        );
        let map = f.reg(OwnerClass::Base).keymap("m");
        assert!(
            register(&mut f.reg(OwnerClass::Base), layer("transient", 1000, map)).is_err(),
            "1000 is reserved for transients"
        );
        assert!(
            register(&mut f.reg(OwnerClass::Base), layer("mid", 100, map)).is_err(),
            "names are unique"
        );
        let owner =
            f.ed.reg
                .layers
                .iter()
                .find(|l| &*l.name == "mid2")
                .expect("mid2")
                .owner;
        let epoch = f.ed.route().load();
        assert!(!unregister(&mut f.ed, "mid2", UnitId::default()));
        assert!(unregister(&mut f.ed, "mid2", owner));
        assert_eq!(f.ed.route().load(), epoch + 1, "a removed layer changes routing");
        assert!(!unregister(&mut f.ed, "mid2", owner), "once");
    }
}
