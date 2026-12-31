// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Hide unused key file bindings by removing their rows so lookup pays no per-key cost.
//! Overlapping hides can end in either order. Core bindings always stay active.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{KeymapId, UnitId};
use rustc_hash::FxHashSet;

use super::map::{self, Binding, BoundSlot, Keymap, Predicate};
use super::resolve::KeyCtx;
use crate::editor::Editor;
use crate::registry::{Defs, KEY_FILE_UNIT, OwnerClass, RegisterError, Registrar};

pub const CORE: &str = "core";

pub const REGION_INACTIVE: &str = "region.inactive";

struct Row {
    map: KeymapId,
    at: BoundSlot,
    binding: Binding,
    unit: UnitId,
}

impl Row {
    fn base_free(&self, km: &Keymap) -> bool {
        self.at
            .of(km)
            .is_none_or(|slot| slot.get(OwnerClass::Base).is_none())
    }
}

struct Hide {
    areas: FxHashSet<Arc<str>>,
    roots: Vec<Arc<str>>,
    rows: Vec<Row>,
}

impl Hide {
    fn covers(&self, name: &str, area: &str) -> bool {
        area != CORE && (!self.areas.contains(area) || replaced(name, &self.roots))
    }
}

/// Manual restore and unit rollback share the same rows so only the first restores them.
#[derive(Clone)]
pub struct Hidden(Rc<RefCell<Hide>>);

/// The hides in force, oldest first.
#[derive(Default)]
struct InForce(Vec<Hidden>);

impl Hidden {
    /// Restore only free slots from loaded files. Pass rows still hidden to the newest matching hide.
    pub fn restore(&self, ed: &mut Editor) {
        if let Some(in_force) = ed.ext.get_mut::<InForce>() {
            in_force.0.retain(|other| !Rc::ptr_eq(&other.0, &self.0));
        }
        super::repeat::reindex(ed);
        let rows = std::mem::take(&mut self.0.borrow_mut().rows);
        if rows.is_empty() {
            return;
        }
        let others: Vec<Hidden> = ed.ext.get::<InForce>().map(|f| f.0.clone()).unwrap_or_default();
        for row in rows {
            let Some(area) = ed
                .units
                .get(row.unit)
                .and_then(|u| area_of(&u.name))
                .map(Arc::from)
            else {
                continue;
            };
            let Some(km) = ed.reg.keymaps.get_mut(row.map) else {
                continue;
            };
            let heir = others
                .iter()
                .rev()
                .find(|other| other.0.borrow().covers(&km.name, &area));
            if let Some(heir) = heir {
                heir.0.borrow_mut().rows.push(row);
            } else if row.base_free(km) {
                row.at.put(km, OwnerClass::Base, Some((row.binding, row.unit)));
            }
        }
        // A prefix passed to another hide may lead to rows just restored.
        for other in &others {
            keep_used_prefixes(&mut ed.reg.keymaps, &mut other.0.borrow_mut().rows);
        }
        ed.bindings_changed();
    }
}

/// `replace` also hides selected areas' rows in the named maps and their implicit prefixes.
pub fn hide(reg: &mut Registrar<'_>, areas: &[&str], replace: &[&str]) -> Hidden {
    let roots: Vec<Arc<str>> = replace.iter().map(|name| Arc::from(*name)).collect();
    for name in &roots {
        reg.keymap_id(name);
    }
    let areas: FxHashSet<Arc<str>> = areas.iter().map(|area| Arc::from(*area)).collect();
    let ed = reg.editor();
    let hidden_units: FxHashSet<UnitId> = ed
        .units
        .iter()
        .filter(|(_, unit)| area_of(&unit.name).is_some_and(|area| area != CORE && !areas.contains(area)))
        .map(|(id, _)| id)
        .collect();
    let replaced_units: FxHashSet<UnitId> = if roots.is_empty() {
        FxHashSet::default()
    } else {
        ed.units
            .iter()
            .filter(|(_, unit)| area_of(&unit.name).is_some_and(|area| area != CORE))
            .map(|(id, _)| id)
            .collect()
    };
    let mut rows = Vec::new();
    if !hidden_units.is_empty() || !replaced_units.is_empty() {
        let scope: Vec<(KeymapId, bool)> = ed
            .reg
            .keymaps
            .iter()
            .map(|(id, km)| (id, replaced(&km.name, &roots)))
            .collect();
        for (map, whole) in scope {
            let units = if whole { &replaced_units } else { &hidden_units };
            if units.is_empty() {
                continue;
            }
            let Some(km) = ed.reg.keymaps.get_mut(map) else {
                continue;
            };
            for at in set_slots(km, units) {
                if let Some((binding, unit)) = at.put(km, OwnerClass::Base, None) {
                    rows.push(Row {
                        map,
                        at,
                        binding,
                        unit,
                    });
                }
            }
        }
        keep_used_prefixes(&mut ed.reg.keymaps, &mut rows);
    }
    if !rows.is_empty() {
        ed.bindings_changed();
    }
    let hidden = Hidden(Rc::new(RefCell::new(Hide { areas, roots, rows })));
    ed.ext.get_or_default::<InForce>().0.push(hidden.clone());
    super::repeat::reindex(ed);
    let undo = hidden.clone();
    reg.record(move |cx| undo.restore(cx.editor()));
    hidden
}

/// The first file to use a prefix owns it, but other files may still need it.
/// Restoring a prefix can make its own parent necessary again.
fn keep_used_prefixes(keymaps: &mut Defs<KeymapId, Keymap>, rows: &mut Vec<Row>) {
    let used = |keymaps: &Defs<KeymapId, Keymap>, row: &Row| {
        let Binding::Prefix(sub) = row.binding else {
            return false;
        };
        keymaps
            .get(sub)
            .is_some_and(|km| km.implicit_prefix && !km.is_empty())
            && keymaps.get(row.map).is_some_and(|km| row.base_free(km))
    };
    while let Some(index) = rows.iter().position(|row| used(keymaps, row)) {
        let row = rows.swap_remove(index);
        if let Some(km) = keymaps.get_mut(row.map) {
            row.at.put(km, OwnerClass::Base, Some((row.binding, row.unit)));
        }
    }
}

/// Implicit prefix names append a space and the key sequence to the root map's name.
fn replaced(name: &str, roots: &[Arc<str>]) -> bool {
    roots.iter().any(|root| {
        name.strip_prefix(&**root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })
}

pub fn area_of(unit: &str) -> Option<&str> {
    unit.strip_prefix(KEY_FILE_UNIT)
}

/// Omitting a key file also drops its repeat groups.
pub(crate) fn left_out(ed: &Editor, unit: UnitId) -> bool {
    let Some(area) = ed.units.get(unit).and_then(|u| area_of(&u.name)) else {
        return false;
    };
    area != CORE
        && ed.ext.get::<InForce>().is_some_and(|in_force| {
            in_force
                .0
                .iter()
                .any(|hide| !hide.0.borrow().areas.contains(area))
        })
}

pub fn is_set_unit(ed: &Editor, unit: UnitId) -> bool {
    ed.units.get(unit).is_some_and(|u| area_of(&u.name).is_some())
}

pub fn is_core_unit(ed: &Editor, unit: UnitId) -> bool {
    ed.units.get(unit).is_some_and(|u| area_of(&u.name) == Some(CORE))
}

/// A new scheme can select openers that the current one hides. An implicit
/// map's name already includes the keys leading up to the named opener.
pub fn named_prefixes(ed: &Editor) -> Vec<[String; 4]> {
    let mut rows = Vec::new();
    let mut add = |map, at, binding: &Binding, unit| {
        if let (BoundSlot::Key(key), Binding::Prefix(sub)) = (at, binding)
            && let Some(target) = ed.reg.keymaps.get(*sub).filter(|m| !m.implicit_prefix)
            && let Some(area) = ed.units.get(unit).and_then(|u| area_of(&u.name))
            && let Some(name) = ed.reg.keymaps.name_of(map)
        {
            let path = format!("{name} {key}");
            if let Some((place, keys)) = path.split_once(' ') {
                rows.push([
                    area.to_owned(),
                    place.to_owned(),
                    keys.to_owned(),
                    target.name.to_string(),
                ]);
            }
        }
    };
    for (map, km) in ed.reg.keymaps.iter() {
        for (&key, slot) in km.bindings() {
            if let Some((binding, unit)) = slot.get(OwnerClass::Base) {
                add(map, BoundSlot::Key(key), binding, *unit);
            }
        }
    }
    if let Some(hidden) = ed.ext.get::<InForce>() {
        for hide in &hidden.0 {
            for row in &hide.0.borrow().rows {
                add(row.map, row.at, &row.binding, row.unit);
            }
        }
    }
    rows
}

fn set_slots(km: &Keymap, units: &FxHashSet<UnitId>) -> Vec<BoundSlot> {
    let from_set = |slot: &map::Slot| {
        slot.get(OwnerClass::Base)
            .is_some_and(|(_, unit)| units.contains(unit))
    };
    let mut slots: Vec<BoundSlot> = km
        .bindings()
        .filter(|(_, slot)| from_set(slot))
        .map(|(key, _)| BoundSlot::Key(*key))
        .collect();
    slots.extend(
        km.remaps()
            .filter(|(_, slot)| from_set(slot))
            .map(|(command, _)| BoundSlot::Remap(*command)),
    );
    if from_set(km.default_slot()) {
        slots.push(BoundSlot::Default);
    }
    if from_set(km.printable_slot()) {
        slots.push(BoundSlot::Printable);
    }
    slots
}

fn region_inactive(k: &KeyCtx<'_>) -> bool {
    k.view()
        .and_then(|view| k.editor().views.get(view))
        .is_none_or(|v| !v.sels.region.is_active())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    map::define_predicate(reg, REGION_INACTIVE, Predicate::Key(region_inactive))
}
