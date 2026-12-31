// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Mode rollback frees the name but leaves existing buffers on the old definition.
//! Registering the same name and kind again transfers references to the new definition.

use std::sync::Arc;

use ned_base::{KeymapId, LanguageId, ModeId, OptionId, StateId, UnitId};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::editor::Editor;
use crate::keymap::places::{self, Holder};
use crate::option::ScopeMask;
use crate::registry::{Defs, RegisterError, Registrar, too_many};
use crate::value::{Callback, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModeKind {
    Major,
    Minor { global: bool },
}

/// Mode detection shares language manifest rules. Handle `-*- mode -*-` cookies separately.
pub use ned_lang::def::{Detect, Sniff};

#[derive(Clone, Debug)]
pub enum ModePredicate {
    Derived(ModeId),
    /// The mode may be defined later.
    Named(Arc<str>),
    Not(Box<ModePredicate>),
    Any(Vec<ModePredicate>),
    /// Like other script hooks, this runs later with the buffer as its argument.
    Script(Callback),
}

impl ModePredicate {
    pub(crate) fn rebind(&mut self, old: ModeId, new: ModeId) {
        match self {
            ModePredicate::Derived(m) if *m == old => *m = new,
            ModePredicate::Not(inner) => inner.rebind(old, new),
            ModePredicate::Any(all) => all.iter_mut().for_each(|p| p.rebind(old, new)),
            ModePredicate::Derived(_) | ModePredicate::Named(_) | ModePredicate::Script(_) => {}
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModeDef {
    pub id: ModeId,
    pub name: Arc<str>,
    pub kind: ModeKind,
    /// Major modes inherit this parent's keymap. Setup runs root to leaf, teardown leaf to root.
    pub parent: Option<ModeId>,
    /// For derivation tests only.
    pub extra_parents: SmallVec<[ModeId; 2]>,
    /// Its mode-line text.
    pub lighter: Option<Arc<str>>,
    /// The place of its keys, called like the mode.
    pub keymap: KeymapId,
    pub options: Vec<(OptionId, Value)>,
    pub detect: Detect,
    pub language: Option<LanguageId>,
    /// Fallback when modal editing is configured but the table omits this mode.
    pub initial_state: Option<StateId>,
    /// Doubles as the minor mode's enable hook. Global hooks receive `nil` for the buffer.
    pub setup: Option<Callback>,
    /// Doubles as the minor mode's disable hook.
    pub teardown: Option<Callback>,
    pub globalize: Option<ModePredicate>,
    pub owner: UnitId,
    pub doc: Arc<str>,
}

impl ModeDef {
    pub fn is_major(&self) -> bool {
        self.kind == ModeKind::Major
    }
}

#[derive(Default)]
struct Registrations {
    /// Restore these parents on rollback.
    keymap_parents: FxHashMap<ModeId, SmallVec<[KeymapId; 2]>>,
    forgotten: FxHashMap<Arc<str>, SmallVec<[ModeId; 1]>>,
}

fn holder(kind: ModeKind) -> Holder {
    match kind {
        ModeKind::Major => Holder::Mode,
        ModeKind::Minor { .. } => Holder::Minor,
    }
}

pub(crate) fn register(reg: &mut Registrar<'_>, mut d: ModeDef) -> Result<ModeId, RegisterError> {
    check_parents(&reg.editor().reg.modes, &d)?;
    check_options(reg.editor(), &mut d)?;
    let patterns = super::detect::compile(&d.detect)?;
    places::claim(reg, &d.name, holder(d.kind))?;
    let keymap = reg.keymap(&d.name);
    let parent_map = d
        .parent
        .and_then(|p| reg.editor().reg.modes.get(p))
        .map(|p| p.keymap);
    let unit = reg.unit();
    let ed = reg.editor();
    let id = ed.reg.modes.next_id().ok_or_else(|| too_many("modes"))?;
    d.id = id;
    d.owner = unit;
    d.keymap = keymap;
    let (name, kind) = (Arc::clone(&d.name), d.kind);
    ed.reg
        .modes
        .insert(Arc::clone(&name), d)
        .ok_or_else(|| RegisterError::Duplicate {
            what: "mode",
            name: Arc::clone(&name),
        })?;
    if let Some(km) = ed.reg.keymaps.get_mut(keymap) {
        let previous = std::mem::replace(&mut km.parents, parent_map.into_iter().collect());
        ed.ext
            .get_or_default::<Registrations>()
            .keymap_parents
            .insert(id, previous);
    }
    super::detect::add_mode(ed, id, patterns);
    let forgotten = ed
        .ext
        .get_or_default::<Registrations>()
        .forgotten
        .remove(&name)
        .unwrap_or_default();
    for old in forgotten {
        if ed.reg.modes.get(old).is_some_and(|o| o.kind == kind) {
            super::activate::rebind(ed, old, id);
        }
    }
    // The mode scope of option reads follows the modes' definitions.
    crate::option::store::invalidate(reg.editor());
    reg.record(move |cx| {
        let ed = cx.editor();
        if unregister(ed, id) {
            crate::option::store::invalidate(ed);
        }
    });
    Ok(id)
}

pub fn unregister(ed: &mut Editor, id: ModeId) -> bool {
    let Some(name) = ed.reg.modes.name_of(id).cloned() else {
        return false;
    };
    let Some(def) = ed.reg.modes.get(id) else {
        return false;
    };
    let (keymap, owner, kind) = (def.keymap, def.owner, def.kind);
    ed.reg.modes.forget(&name, id);
    places::release(ed, &name, holder(kind), owner);
    let registrations = ed.ext.get_or_default::<Registrations>();
    let previous = registrations.keymap_parents.remove(&id);
    registrations.forgotten.entry(name).or_default().push(id);
    if let (Some(km), Some(previous)) = (ed.reg.keymaps.get_mut(keymap), previous) {
        km.parents = previous;
    }
    super::detect::remove_mode(ed, id);
    true
}

/// Check cycles by name because reloading a parent gives it a new ID and rebinds its children.
fn check_parents(modes: &Defs<ModeId, ModeDef>, d: &ModeDef) -> Result<(), RegisterError> {
    let parents = d.parent.iter().chain(&d.extra_parents);
    for &parent in parents.clone() {
        let Some(def) = modes.get(parent) else {
            return Err(RegisterError::Unknown {
                what: "parent mode",
                name: Arc::from(format!("#{}", parent.0)),
            });
        };
        if derivation(modes, parent).any(|id| modes.get(id).is_some_and(|ancestor| ancestor.name == d.name)) {
            return Err(RegisterError::Invalid(Arc::from(format!(
                "mode {} cannot inherit from itself",
                d.name
            ))));
        }
        if !def.is_major() {
            return Err(RegisterError::Invalid(Arc::from(format!(
                "mode `{}`: its parent `{}` is a minor mode",
                d.name, def.name
            ))));
        }
    }
    if !d.is_major() && parents.count() > 0 {
        return Err(RegisterError::Invalid(Arc::from(format!(
            "minor mode `{}` cannot have parents",
            d.name
        ))));
    }
    Ok(())
}

fn check_options(ed: &Editor, d: &mut ModeDef) -> Result<(), RegisterError> {
    let name = &d.name;
    let invalid = |why: String| Err(RegisterError::Invalid(Arc::from(format!("mode `{name}`: {why}"))));
    for (option, value) in &mut d.options {
        let Some(def) = ed.reg.options.get(*option) else {
            return invalid(format!("no option #{}", option.0));
        };
        if !def.scopes.contains(ScopeMask::MODE) {
            return invalid(format!("option `{}` cannot be set per mode", def.name));
        }
        // As when setting an option, normalize the value before checking it.
        *value = def.ty.normalize(std::mem::take(value));
        if !def.ty.accepts(value) {
            return invalid(format!("option `{}` does not take {value:?}", def.name));
        }
        if let Err(why) = def.ty.check(value) {
            return invalid(format!("option `{}`: {why}", def.name));
        }
    }
    Ok(())
}

pub fn derived_p(modes: &Defs<ModeId, ModeDef>, mode: ModeId, ancestor: ModeId) -> bool {
    derivation(modes, mode).any(|id| id == ancestor)
}

pub(crate) fn derivation(modes: &Defs<ModeId, ModeDef>, mode: ModeId) -> impl Iterator<Item = ModeId> + '_ {
    let mut stack: SmallVec<[ModeId; 8]> = SmallVec::from_slice(&[mode]);
    let mut seen: SmallVec<[ModeId; 8]> = SmallVec::new();
    std::iter::from_fn(move || {
        loop {
            let id = stack.pop()?;
            if !seen.contains(&id) {
                seen.push(id);
                if let Some(def) = modes.get(id) {
                    stack.extend(def.parent);
                    stack.extend(def.extra_parents.iter().copied());
                }
                return Some(id);
            }
        }
    })
}

/// The setup chain of `mode`: the mode and its parents, leaf first (extra parents are not in it).
pub fn ancestry(modes: &Defs<ModeId, ModeDef>, mode: ModeId) -> SmallVec<[ModeId; 4]> {
    let mut chain: SmallVec<[ModeId; 4]> = SmallVec::new();
    let mut at = Some(mode);
    while let Some(m) = at.filter(|m| !chain.contains(m)) {
        chain.push(m);
        at = modes.get(m).and_then(|d| d.parent);
    }
    chain
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn def(name: &str, kind: ModeKind, parent: Option<ModeId>, extra: &[ModeId]) -> ModeDef {
        ModeDef {
            id: ModeId(0),
            name: Arc::from(name),
            kind,
            parent,
            extra_parents: SmallVec::from_slice(extra),
            lighter: None,
            keymap: KeymapId(0),
            options: Vec::new(),
            detect: Detect::default(),
            language: None,
            initial_state: None,
            setup: None,
            teardown: None,
            globalize: None,
            owner: UnitId::default(),
            doc: Arc::from("A test mode."),
        }
    }

    fn modes() -> Defs<ModeId, ModeDef> {
        let mut modes = Defs::default();
        let add = |modes: &mut Defs<ModeId, ModeDef>, d: ModeDef| {
            let name = Arc::clone(&d.name);
            modes.insert(name, d).expect("a free name")
        };
        let root = add(&mut modes, def("plain", ModeKind::Major, None, &[]));
        let code = add(&mut modes, def("code", ModeKind::Major, Some(root), &[]));
        let c = add(&mut modes, def("c", ModeKind::Major, Some(code), &[]));
        add(&mut modes, def("c-ts", ModeKind::Major, Some(code), &[c]));
        add(
            &mut modes,
            def("trim", ModeKind::Minor { global: false }, None, &[]),
        );
        modes
    }

    #[test]
    fn reloading_a_parent_cannot_close_a_cycle() {
        let mut modes = modes();
        let parent = modes.id("code").unwrap();
        let child = modes.id("c-ts").unwrap();
        modes.forget("code", parent);
        for d in [
            def("code", ModeKind::Major, Some(child), &[]),
            def("code", ModeKind::Major, None, &[child]),
        ] {
            assert!(check_parents(&modes, &d).is_err());
        }
    }
}
