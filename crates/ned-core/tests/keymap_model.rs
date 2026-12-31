// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare the resolver with a model built from the generated bindings. Reading the editor's
//! keymaps would hide registration errors.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use ned_base::{KeymapId, UnitId};
use ned_core::command::args::Args;
use ned_core::command::{CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::keymap::layer::{self, LayerDef, LayerWhen};
use ned_core::keymap::map;
use ned_core::keymap::resolve::{LookupOpts, Outcome, lookup_in};
use ned_core::keymap::{Binding, KeyCtx, Predicate};
use ned_core::registry::{OwnerClass, Registrar};
use ned_display::{Key, RouteEpoch, parse_keys};
use proptest::prelude::*;

/// Only the first three indices take the printable fallback.
const KEYS: [&str; 8] = ["a", "b", "A", "C-x", "<backspace>", "DEL", "<f1>", "S-<f1>"];

/// Reserve `SELF` for the global printable slot, outside the generator's range.
const COMMANDS: u8 = 4;
const SELF: u8 = COMMANDS;

const MAPS: u8 = 6;

const CLASSES: [OwnerClass; 4] = [
    OwnerClass::Base,
    OwnerClass::Scheme,
    OwnerClass::Package,
    OwnerClass::User,
];

#[derive(Clone, Debug, PartialEq)]
enum B {
    Cmd(u8),
    Missing,
    Prefix(u8),
    Hide,
    Undefined,
    When(bool, Box<B>),
}

/// One binding per owner class, `Base` first.
type Slot = [Option<B>; 4];

#[derive(Clone, Debug, Default)]
struct MapSpec {
    keys: BTreeMap<usize, Slot>,
    default: Slot,
    printable: Slot,
    remaps: BTreeMap<u8, Slot>,
    parents: Vec<u8>,
}

/// Layers run from highest priority down to the implicit global map.
#[derive(Clone, Debug)]
struct World {
    maps: Vec<MapSpec>,
    layers: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    Command(String),
    Prefix,
    Undefined,
    Unknown,
}

fn cmd_name(c: u8) -> String {
    if c == SELF {
        "m.self".to_owned()
    } else {
        format!("m.c{c}")
    }
}

// Reference lookup ported from GNU Emacs's `access_keymap_1` in src/keymap.c
// (docs/legal/THIRD_PARTY.d/editor-ports.md). Multiple parents use `make-composed-keymap` semantics.
// ned treats printable bindings and remaps as pseudo-events that cannot start a prefix.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ev {
    Key(usize),
    Printable,
    Remap(u8),
}

#[derive(Clone, Debug)]
enum Km {
    Map(u8),
    Composed(Vec<Km>),
}

#[derive(Clone, Debug)]
enum Elt {
    /// `(EV . BINDING)` with `None` for nil.
    Bind(Ev, Option<B>),
    /// `(t . BINDING)`.
    Default(Option<B>),
    /// The `keymap` symbol that starts the parent's elements.
    Parent,
    Sub(Km),
}

#[derive(Clone, Debug)]
enum Val {
    Unbound,
    Nil,
    Map(Km),
    Other(B),
}

fn global() -> MapSpec {
    let mut printable: Slot = Default::default();
    printable[3] = Some(B::Cmd(SELF));
    MapSpec {
        printable,
        ..MapSpec::default()
    }
}

/// `Some(None)` hides a binding. `None` means no owner class applies.
fn element(slot: &Slot) -> Option<Option<B>> {
    let b = slot.iter().rev().flatten().find_map(unwrap)?;
    Some((*b != B::Hide).then(|| b.clone()))
}

fn value(b: Option<&B>) -> Val {
    match b {
        None => Val::Nil,
        Some(B::Prefix(m)) => Val::Map(Km::Map(*m)),
        Some(b) => Val::Other(b.clone()),
    }
}

struct Reference<'w> {
    w: &'w World,
    global: MapSpec,
}

impl Reference<'_> {
    fn map(&self, m: u8) -> &MapSpec {
        self.w.maps.get(usize::from(m)).unwrap_or(&self.global)
    }

    fn roots(&self) -> Vec<Km> {
        let mut roots: Vec<Km> = self.w.layers.iter().map(|&m| Km::Map(m)).collect();
        roots.push(Km::Map(MAPS));
        roots
    }

    fn elements(&self, km: &Km) -> Vec<Elt> {
        let m = match km {
            Km::Composed(maps) => return maps.iter().cloned().map(Elt::Sub).collect(),
            Km::Map(m) => *m,
        };
        let spec = self.map(m);
        let mut out: Vec<Elt> = Vec::new();
        for (&k, slot) in &spec.keys {
            out.extend(element(slot).map(|b| Elt::Bind(Ev::Key(k), b)));
        }
        let not_prefix = |b: &Option<B>| !matches!(b, Some(B::Prefix(_)));
        out.extend(
            element(&spec.printable)
                .filter(not_prefix)
                .map(|b| Elt::Bind(Ev::Printable, b)),
        );
        for (&c, slot) in &spec.remaps {
            out.extend(
                element(slot)
                    .filter(not_prefix)
                    .map(|b| Elt::Bind(Ev::Remap(c), b)),
            );
        }
        out.extend(element(&spec.default).map(Elt::Default));
        match spec.parents.as_slice() {
            [] => {}
            [parent] => {
                out.push(Elt::Parent);
                out.extend(self.elements(&Km::Map(*parent)));
            }
            parents => {
                out.push(Elt::Parent);
                out.extend(parents.iter().map(|&p| Elt::Sub(Km::Map(p))));
            }
        }
        out
    }

    /// Prefixes merge until a non-prefix binding stops the search. An explicit nil blocks
    /// inheritance at the next parent unless superseded. A `[t]` default cannot be a prefix.
    fn access(&self, elts: &[Elt], ev: Ev, mut t_ok: bool) -> Val {
        let mut t_binding = Val::Unbound;
        let mut retval = Val::Unbound;
        let mut merged: Vec<Km> = Vec::new();
        for (i, elt) in elts.iter().enumerate() {
            let val = match elt {
                Elt::Parent => match retval {
                    Val::Nil => break,
                    Val::Unbound => continue,
                    _ => {
                        if let Val::Map(parent) = self.access(&elts[i + 1..], ev, t_ok) {
                            merged.push(parent);
                        }
                        break;
                    }
                },
                Elt::Sub(km) => self.access(&self.elements(km), ev, t_ok),
                Elt::Bind(bound, b) if *bound == ev => value(b.as_ref()),
                Elt::Default(b) if t_ok => {
                    t_binding = value(b.as_ref());
                    t_ok = false;
                    continue;
                }
                Elt::Bind(..) | Elt::Default(_) => continue,
            };
            match val {
                Val::Unbound => {}
                Val::Map(km) if matches!(retval, Val::Unbound | Val::Nil) => retval = Val::Map(km),
                Val::Map(km) => merged.push(km),
                Val::Nil => {
                    if matches!(retval, Val::Unbound) {
                        retval = Val::Nil;
                    }
                }
                Val::Other(b) => {
                    if matches!(retval, Val::Unbound | Val::Nil) {
                        retval = Val::Other(b);
                    }
                    break;
                }
            }
        }
        match retval {
            Val::Unbound if matches!(t_binding, Val::Map(_)) => Val::Unbound,
            Val::Unbound => t_binding,
            Val::Map(first) if !merged.is_empty() => {
                Val::Map(Km::Composed(std::iter::once(first).chain(merged).collect()))
            }
            found => found,
        }
    }

    fn lookup(&self, km: &Km, ev: Ev, t_ok: bool) -> Val {
        self.access(&self.elements(km), ev, t_ok)
    }

    fn step(&self, cursors: &[Km], k: usize) -> (Option<B>, Vec<Km>) {
        let mut next = Vec::new();
        for km in cursors {
            match self.lookup(km, Ev::Key(k), true) {
                Val::Map(sub) => next.push(sub),
                Val::Other(b) if next.is_empty() => return (Some(b), next),
                Val::Other(_) => break,
                Val::Nil | Val::Unbound => {}
            }
        }
        (None, next)
    }

    fn resolve(&self, keys: &[usize]) -> Answer {
        let Some((&last, pending)) = keys.split_last() else {
            return Answer::Undefined;
        };
        let mut cursors = self.roots();
        for &k in pending {
            match self.step(&cursors, k) {
                (None, next) if !next.is_empty() => cursors = next,
                _ => return Answer::Undefined,
            }
        }
        let tries = std::iter::once(last).chain(fallback(last));
        for (i, k) in tries.enumerate() {
            match self.step(&cursors, k) {
                (Some(b), _) => return self.finish(b),
                (None, next) if !next.is_empty() => return Answer::Prefix,
                _ => {}
            }
            if i == 0 && k < 3 {
                let printable = cursors
                    .iter()
                    .find_map(|km| match self.lookup(km, Ev::Printable, false) {
                        Val::Other(b) => Some(b),
                        _ => None,
                    });
                if let Some(b) = printable {
                    return self.finish(b);
                }
            }
        }
        Answer::Undefined
    }

    /// Remaps apply only once.
    fn finish(&self, b: B) -> Answer {
        let b = match b {
            B::Cmd(c) => self
                .roots()
                .iter()
                .find_map(|km| match self.lookup(km, Ev::Remap(c), false) {
                    Val::Other(r) => Some(r),
                    _ => None,
                })
                .unwrap_or(B::Cmd(c)),
            b => b,
        };
        match b {
            B::Cmd(c) => Answer::Command(cmd_name(c)),
            B::Missing => Answer::Unknown,
            _ => Answer::Undefined,
        }
    }
}

fn unwrap(b: &B) -> Option<&B> {
    match b {
        B::When(true, inner) => unwrap(inner),
        B::When(false, _) => None,
        b => Some(b),
    }
}

/// The fallback of a key of the model: `<backspace>` → `DEL`, `S-<f1>` → `<f1>`.
fn fallback(k: usize) -> Option<usize> {
    match k {
        4 => Some(5),
        7 => Some(6),
        _ => None,
    }
}

fn record(_cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    Ok(())
}

fn yes(_: &KeyCtx<'_>) -> bool {
    true
}

fn no(_: &KeyCtx<'_>) -> bool {
    false
}

fn binding(b: &B, ids: &[KeymapId]) -> Binding {
    match b {
        B::Cmd(c) => Binding::command(&cmd_name(*c)),
        B::Missing => Binding::command("m.missing"),
        B::Prefix(m) => Binding::Prefix(ids[usize::from(*m)]),
        B::Hide => Binding::Hide,
        B::Undefined => Binding::Undefined,
        B::When(holds, inner) => {
            let predicate: fn(&KeyCtx<'_>) -> bool = if *holds { yes } else { no };
            Binding::when(binding(inner, ids), Predicate::Key(predicate))
        }
    }
}

fn editor(w: &World) -> Editor {
    let mut ed = Editor::new(RouteEpoch::new());
    let core = ed.units.open("ned-core");
    ned_core::install(&mut Registrar::new(&mut ed, core, OwnerClass::Base)).expect("the core registers");
    ed.start(PathBuf::from("/"), (640, 480), 1.0);
    let unit = ed.units.open("model");
    let mut reg = Registrar::new(&mut ed, unit, OwnerClass::Base);
    for c in 0..=COMMANDS {
        reg.command(CommandDef::anywhere(
            &cmd_name(c),
            "A model command.",
            Handler::Sync(record),
        ))
        .expect("a command");
    }
    let ids: Vec<KeymapId> = (0..MAPS).map(|m| reg.keymap(&format!("model:{m}"))).collect();
    for (m, spec) in w.maps.iter().enumerate() {
        let name = format!("model:{m}");
        let mut slots: Vec<(String, &Slot)> =
            spec.keys.iter().map(|(&k, s)| (KEYS[k].to_owned(), s)).collect();
        slots.push(("[t]".to_owned(), &spec.default));
        slots.push(("[printable]".to_owned(), &spec.printable));
        slots.extend(
            spec.remaps
                .iter()
                .map(|(&c, s)| (format!("<remap> <{}>", cmd_name(c)), s)),
        );
        for (at, slot) in slots {
            for (class, b) in CLASSES.iter().zip(slot) {
                if let Some(b) = b {
                    let mut reg = Registrar::new(&mut ed, unit, *class);
                    map::bind(&mut reg, &name, &at, binding(b, &ids)).expect("a binding");
                }
            }
        }
        let parents: Vec<KeymapId> = spec.parents.iter().map(|&p| ids[usize::from(p)]).collect();
        map::define(
            &mut Registrar::new(&mut ed, unit, OwnerClass::Base),
            &name,
            None,
            Some(parents.as_slice()),
        )
        .expect("parents");
    }
    let mut reg = Registrar::new(&mut ed, unit, OwnerClass::User);
    map::bind(
        &mut reg,
        "global",
        "[printable]",
        Binding::command(&cmd_name(SELF)),
    )
    .expect("a binding");
    // Only the generated layers may bind `C-x` as a prefix.
    map::bind(&mut reg, "global", "C-x", Binding::Undefined).expect("a binding");
    for (i, &m) in w.layers.iter().enumerate() {
        let priority = 990 - 10 * i32::try_from(i).expect("few layers");
        let def = LayerDef {
            name: Arc::from(format!("model-{i}")),
            priority,
            keymap: ids[usize::from(m)],
            when: LayerWhen::Always,
            owner: UnitId::default(),
            registered: 0,
        };
        layer::register(&mut Registrar::new(&mut ed, unit, OwnerClass::Base), def).expect("a layer");
    }
    ed
}

fn engine(ed: &Editor, keys: &[usize]) -> Answer {
    let view = ed
        .focused_frame()
        .and_then(|f| ed.focused_view(f))
        .expect("a window");
    let keys: Vec<Key> = keys
        .iter()
        .map(|&k| parse_keys(KEYS[k]).expect("a key").keys()[0])
        .collect();
    match lookup_in(ed, view, &keys, LookupOpts::default()).outcome {
        Outcome::Command(id) => Answer::Command(ed.reg.commands.get(id).expect("a command").name.to_string()),
        Outcome::Prefix => Answer::Prefix,
        Outcome::Undefined => Answer::Undefined,
        Outcome::Unknown(_) => Answer::Unknown,
        Outcome::Aborted => unreachable!("no script predicates in the model"),
    }
}

fn plain() -> impl Strategy<Value = B> {
    prop_oneof![
        4 => (0..COMMANDS).prop_map(B::Cmd),
        1 => Just(B::Missing),
        5 => (0..MAPS).prop_map(B::Prefix),
        2 => Just(B::Hide),
        1 => Just(B::Undefined),
    ]
}

fn any_binding() -> impl Strategy<Value = B> {
    prop_oneof![
        5 => plain(),
        2 => (any::<bool>(), plain()).prop_map(|(holds, b)| B::When(holds, Box::new(b))),
    ]
}

fn slot() -> impl Strategy<Value = Slot> {
    proptest::array::uniform4(proptest::option::weighted(0.3, any_binding()))
}

fn sparse_slot() -> impl Strategy<Value = Slot> {
    prop_oneof![3 => Just(Slot::default()), 1 => slot()]
}

fn map_spec(m: u8) -> impl Strategy<Value = MapSpec> {
    let parents = proptest::sample::subsequence(
        (m + 1..MAPS).collect::<Vec<u8>>(),
        0..=usize::from(MAPS - m - 1).min(3),
    )
    .prop_shuffle();
    (
        proptest::collection::btree_map(0..KEYS.len(), slot(), 0..7),
        sparse_slot(),
        sparse_slot(),
        proptest::collection::btree_map(0..COMMANDS, slot(), 0..2),
        parents,
    )
        .prop_map(|(keys, default, printable, remaps, parents)| MapSpec {
            keys,
            default,
            printable,
            remaps,
            parents,
        })
}

fn world() -> impl Strategy<Value = World> {
    let maps = (0..MAPS).map(map_spec).collect::<Vec<_>>();
    let layers = proptest::sample::subsequence((0..MAPS).collect::<Vec<u8>>(), 1..=4).prop_shuffle();
    (maps, layers).prop_map(|(maps, layers)| World { maps, layers })
}

fn sequences() -> impl Strategy<Value = Vec<Vec<usize>>> {
    proptest::collection::vec(proptest::collection::vec(0..KEYS.len(), 1..=4), 1..16)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn the_resolver_agrees_with_the_reference(w in world(), seqs in sequences()) {
        let ed = editor(&w);
        let reference = Reference { w: &w, global: global() };
        for keys in &seqs {
            let names: Vec<&str> = keys.iter().map(|&k| KEYS[k]).collect();
            prop_assert_eq!(engine(&ed, keys), reference.resolve(keys), "keys {:?} in {:?}", names, w);
        }
    }
}
