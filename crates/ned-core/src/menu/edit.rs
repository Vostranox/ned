// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Apply edits to the unexpanded definition. Check generated menus when next built
//! so loading a scheme doesn't build every menu. Each layer belongs to its unit or scheme.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{CommandId, UnitId};
use ned_display::{Key, parse_keys};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{DEFAULT_DETAIL, Group, MAX_DETAIL, MenuSpec, Suffix, SuffixAction, engine};
use crate::command::CommandDef;
use crate::editor::Editor;
use crate::lua_syntax::string_literal;
use crate::registry::{Defs, OwnerClass, RegisterError, Registrar};
use crate::{AsyncCx, CmdError, CmdResult, Cx, Invocation};

type Commands = Defs<CommandId, CommandDef>;

#[derive(Clone, Copy)]
pub struct Entry<'a> {
    pub id: &'a Arc<str>,
    pub key: &'a Arc<str>,
    pub text: &'a Arc<str>,
    /// The first detail that shows this item, or zero to hide it.
    pub detail: u8,
    pub action: Option<&'a SuffixAction>,
    pub conditional: bool,
}

impl MenuSpec {
    /// Every entry, including hidden entries, in definition order.
    pub fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        self.switches
            .iter()
            .map(|s| Entry {
                id: &s.id,
                key: &s.key,
                text: &s.desc,
                detail: s.detail,
                action: None,
                conditional: false,
            })
            .chain(self.options.iter().map(|o| Entry {
                id: &o.id,
                key: &o.key,
                text: &o.desc,
                detail: o.detail,
                action: None,
                conditional: false,
            }))
            .chain(self.groups.iter().flat_map(|g| {
                g.suffixes.iter().map(move |s| Entry {
                    id: &s.id,
                    key: &s.key,
                    text: &s.desc,
                    detail: s.detail,
                    action: Some(&s.action),
                    conditional: s.conditional(g),
                })
            }))
    }

    /// Checks identities before a generator can hide one of two identically named rows.
    pub fn validate_ids(&self) -> Result<(), RegisterError> {
        let mut seen = FxHashMap::default();
        for entry in self.entries() {
            if entry.id.is_empty() {
                return Err(RegisterError::Invalid(
                    format!("menu {}: {} ({}) needs an id", self.name, entry.text, entry.key).into(),
                ));
            }
            if let Some(other) = seen.insert(entry.id, entry) {
                return Err(RegisterError::Invalid(
                    format!(
                        "menu {}: duplicate id {} for {} ({}) and {} ({}), give each a distinct id",
                        self.name, entry.id, other.text, other.key, entry.text, entry.key
                    )
                    .into(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupRef {
    /// The first group with this heading; a new group when none has it.
    Title(Arc<str>),
    /// The group at this position, counting from 1.
    Number(usize),
}

#[derive(Clone, Debug, Default)]
pub struct Change {
    pub key: Option<Arc<str>>,
    pub text: Option<Arc<str>>,
    pub action: Option<SuffixAction>,
    pub detail: Option<u8>,
    pub group: Option<GroupRef>,
    /// The suffix a new or moved suffix follows, even one the same edit removes.
    pub after: Option<Arc<str>>,
}

impl Change {
    fn places(&self) -> bool {
        self.group.is_some() || self.after.is_some()
    }
}

/// A missing change (Lua false) removes the entry.
#[derive(Clone, Debug, Default)]
pub struct Edit {
    pub source: Arc<str>,
    pub detail: Option<u8>,
    /// Changes by stable id. Sorted so Lua table iteration never decides placement or conflicts.
    pub entries: BTreeMap<Arc<str>, Option<Change>>,
}

/// Run outside an update so the generator can read the editor through `AsyncCx`.
pub type Templates = fn(&AsyncCx, Option<&str>) -> Result<Vec<MenuSpec>, CmdError>;

/// Opens a submenu that was not built with its parent. Returns false for another feature's menus.
pub type OpenSubmenu =
    for<'a> fn(&'a AsyncCx, &'a Invocation, &'a str) -> LocalBoxFuture<'a, Result<bool, CmdError>>;

#[derive(Clone, Copy)]
pub struct Generator {
    pub templates: Templates,
    pub open: OpenSubmenu,
    /// Rebuild or drop a cached menu after an edit. Ignore other features' menus.
    pub changed: fn(&mut Cx<'_>, &str),
    /// Rebuild a dropped menu before opening it by name. Return false for other features.
    pub rebuild: fn(&mut Cx<'_>, &str) -> bool,
}

struct Layer {
    class: OwnerClass,
    requested: Rc<Edit>,
    accepted: Rc<Edit>,
}

#[derive(Default)]
struct Stack {
    // For validation only. Opening a card still uses fresh data.
    base: Option<Rc<MenuSpec>>,
    layers: Vec<Layer>,
}

impl Stack {
    // A new scheme may free keys previously refused in higher layers.
    fn resolve(&mut self, commands: &Commands, owners: &Owners, warnings: &mut Vec<String>) {
        let Some(base) = &self.base else { return };
        let mut before = (**base).clone();
        let mut sources = FxHashMap::default();
        let count = self.layers.len();
        for (i, layer) in self.layers.iter_mut().enumerate() {
            let mut edit = (*layer.requested).clone();
            let prior = warnings.len();
            edit.drop_problems(&before, base, commands, owners, warnings);
            edit.refuse_clashes(&before, &sources, warnings);
            layer.accepted = if prior == warnings.len() {
                Rc::clone(&layer.requested)
            } else {
                Rc::new(edit)
            };
            // Only subsequent layers need the intermediate menu and its key sources.
            if i + 1 == count {
                break;
            }
            layer.accepted.apply(&mut before);
            for (id, change) in &layer.accepted.entries {
                if change.as_ref().is_some_and(|c| c.key.is_some()) {
                    sources.insert(Arc::clone(id), Arc::clone(&layer.accepted.source));
                }
            }
        }
    }
}

#[derive(Default)]
struct Edits {
    generators: Vec<(UnitId, Generator)>,
    menus: FxHashMap<Arc<str>, Stack>,
    switch_menus: FxHashMap<Arc<str>, Rc<MenuSpec>>,
    templates: FxHashSet<Arc<str>>,
}

struct Owners(BTreeMap<Arc<str>, Rc<MenuSpec>>);

impl Owners {
    fn of(ed: &Editor) -> Self {
        let mut menus: BTreeMap<_, _> = ed
            .ext
            .get::<Edits>()
            .map(|e| {
                e.switch_menus
                    .iter()
                    .map(|(k, v)| (Arc::clone(k), Rc::clone(v)))
                    .collect()
            })
            .unwrap_or_default();
        for base in engine::bases(ed) {
            if has_switches(base) {
                menus.insert(Arc::clone(&base.name), Rc::clone(base));
            }
        }
        Self(menus)
    }

    // A command added from another menu could run with switches this menu never shows.
    fn refuse(&self, base: &MenuSpec, command: &str) -> Result<(), String> {
        if lists(base, command) {
            return Ok(());
        }
        match self.0.values().find(|menu| lists(menu, command)) {
            Some(menu) => {
                let title = if menu.title.is_empty() {
                    &menu.name
                } else {
                    &menu.title
                };
                Err(format!(
                    "{command} takes the {title} menu's switches; add it to {}",
                    menu.name
                ))
            }
            None => Ok(()),
        }
    }
}

fn has_switches(spec: &MenuSpec) -> bool {
    !spec.switches.is_empty() || !spec.options.is_empty()
}

fn lists(spec: &MenuSpec, command: &str) -> bool {
    spec.groups
        .iter()
        .flat_map(|g| &g.suffixes)
        .any(|s| matches!(&s.action, SuffixAction::Command(c) if &**c == command))
}

pub(crate) fn has_template(ed: &Editor, name: &str) -> bool {
    ed.ext.get::<Edits>().is_some_and(|e| e.templates.contains(name))
}

/// Learn all menus before building any so edits can check switch ownership.
pub fn learn(ed: &mut Editor, spec: &Rc<MenuSpec>) {
    if super::settings::owner(ed, &spec.name).is_none() {
        ed.ext
            .get_or_default::<Edits>()
            .templates
            .insert(Arc::clone(&spec.name));
    }
    let menus = &mut ed.ext.get_or_default::<Edits>().switch_menus;
    if has_switches(spec) {
        menus.insert(Arc::clone(&spec.name), Rc::clone(spec));
    } else {
        menus.remove(&spec.name);
    }
}

pub fn define_generator(reg: &mut Registrar<'_>, generator: Generator) {
    let unit = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<Edits>()
        .generators
        .push((unit, generator));
    reg.record(move |cx| {
        cx.editor()
            .ext
            .get_or_default::<Edits>()
            .generators
            .retain(|(owner, _)| *owner != unit);
    });
}

fn generators(ed: &Editor) -> Vec<Generator> {
    ed.ext
        .get::<Edits>()
        .map(|e| e.generators.iter().map(|(_, g)| *g).collect())
        .unwrap_or_default()
}

pub(super) fn rebuild(cx: &mut Cx<'_>, name: &str) -> bool {
    generators(cx.editor())
        .into_iter()
        .any(|generator| (generator.rebuild)(cx, name))
}

/// Static menus can link to generated menus that have never been opened.
pub(super) async fn open_submenu(core: &AsyncCx, inv: &Invocation, name: &str) -> CmdResult {
    let providers = core.read(|r| {
        let ed = r.editor();
        if engine::base(ed, name).is_some() {
            return Vec::new();
        }
        generators(ed)
    })?;
    for generator in providers {
        if (generator.open)(core, inv, name).await? {
            return Ok(());
        }
    }
    core.update(|cx| engine::open(cx, name))?
}

pub fn templates(core: &AsyncCx, name: Option<&str>) -> Result<BTreeMap<Arc<str>, Rc<MenuSpec>>, CmdError> {
    let providers = core.read(|r| generators(r.editor()))?;
    let mut out = BTreeMap::new();
    for generator in providers {
        for spec in (generator.templates)(core, name)? {
            spec.validate_ids().map_err(|e| CmdError::user(e.to_string()))?;
            out.insert(Arc::clone(&spec.name), Rc::new(spec));
        }
    }
    core.update(|cx| {
        for spec in out.values() {
            learn(cx.editor(), spec);
        }
    })?;
    core.read(|r| {
        let ed = r.editor();
        for key in engine::names(ed) {
            if name.is_none_or(|n| n == &*key)
                && let Some(base) = engine::base(ed, &key)
            {
                out.insert(key, base);
            }
        }
    })?;
    Ok(out)
}

pub fn defined_bases<'a>(
    ed: &Editor,
    names: impl IntoIterator<Item = &'a Arc<str>>,
) -> BTreeMap<Arc<str>, Rc<MenuSpec>> {
    names
        .into_iter()
        .filter_map(|name| Some((Arc::clone(name), engine::base(ed, name)?)))
        .collect()
}

fn layers<'a>(ed: &'a Editor, name: &str) -> &'a [Layer] {
    ed.ext
        .get::<Edits>()
        .and_then(|e| e.menus.get(name))
        .map_or(&[], |stack| stack.layers.as_slice())
}

pub fn prepare(ed: &mut Editor, base: &Rc<MenuSpec>) {
    let Some(stack) = ed
        .ext
        .get_mut::<Edits>()
        .and_then(|e| e.menus.get_mut(&base.name))
    else {
        return;
    };
    if stack.base.as_ref().is_some_and(|b| Rc::ptr_eq(b, base)) {
        return;
    }
    stack.base = Some(Rc::clone(base));
    let mut warnings = Vec::new();
    resolve_stack(ed, &base.name, &mut warnings);
    for warning in warnings {
        ed.message(warning);
    }
}

fn resolve_stack(ed: &mut Editor, name: &str, warnings: &mut Vec<String>) {
    let owners = Owners::of(ed);
    let Some(stack) = ed.ext.get_mut::<Edits>().and_then(|e| e.menus.get_mut(name)) else {
        return;
    };
    stack.resolve(&ed.reg.commands, &owners, warnings);
}

pub fn prepare_generated(ed: &mut Editor, name: &str, template: impl FnOnce(&Editor) -> MenuSpec) {
    let waiting = ed
        .ext
        .get::<Edits>()
        .and_then(|e| e.menus.get(name))
        .is_some_and(|stack| stack.base.is_none());
    if !waiting {
        return;
    }
    let spec = template(ed);
    match spec.validate_ids() {
        Ok(()) => {
            let spec = Rc::new(spec);
            learn(ed, &spec);
            prepare(ed, &spec);
        }
        Err(error) => ed.message(error.to_string()),
    }
}

pub fn recheck_generated(ed: &mut Editor, name: &str, template: impl FnOnce(&Editor) -> MenuSpec) {
    if let Some(stack) = ed.ext.get_mut::<Edits>().and_then(|e| e.menus.get_mut(name)) {
        stack.base = None;
    }
    prepare_generated(ed, name, template);
}

pub fn has_edits(ed: &Editor, name: &str) -> bool {
    !layers(ed, name).is_empty()
}

pub fn applies(ed: &Editor, name: &str) -> bool {
    !checked(ed, name).is_empty()
}

pub fn key_source<'a>(ed: &'a Editor, spec: &'a MenuSpec, id: &str) -> &'a str {
    layers(ed, &spec.name)
        .iter()
        .rev()
        .find_map(|layer| {
            let edit = &layer.accepted;
            edit.entries
                .get(id)?
                .as_ref()?
                .key
                .as_ref()
                .map(|_| &*edit.source)
        })
        .unwrap_or(&spec.source)
}

pub fn edit_line(name: &str, id: &str, key: &str) -> String {
    format!(
        "ned.menus.edit({}, {{ [{}] = {{ key = {} }} }})",
        string_literal(name),
        string_literal(id),
        string_literal(key)
    )
}

fn checked<'a>(ed: &'a Editor, name: &str) -> &'a [Layer] {
    let resolved = ed
        .ext
        .get::<Edits>()
        .and_then(|e| e.menus.get(name))
        .is_some_and(|stack| stack.base.is_some());
    if resolved { layers(ed, name) } else { &[] }
}

/// Generators must call `prepare_generated` first. Unchecked layers have no effect.
pub fn apply(ed: &Editor, spec: &mut MenuSpec) {
    for layer in checked(ed, &spec.name) {
        layer.accepted.apply(spec);
    }
}

#[derive(Default)]
pub struct Flattened {
    pub removed: FxHashSet<Arc<str>>,
    pub placed: FxHashSet<Arc<str>>,
    /// Re-added suffixes that lost conditions or a stay-open flag. An export can't record
    /// that loss, so reloading would restore them.
    pub ambiguous: Vec<Arc<str>>,
    readded: FxHashSet<Arc<str>>,
}

/// Keep removals in place so exported entries can still refer to them in `after`.
pub fn flattened(ed: &Editor, base: &MenuSpec) -> (MenuSpec, Flattened) {
    let mut spec = base.clone();
    let mut flat = Flattened::default();
    for layer in checked(ed, &base.name) {
        layer.accepted.apply_to(&mut spec, Some(&mut flat));
    }
    let suffix = |spec: &MenuSpec, id: &str| {
        spec.groups
            .iter()
            .flat_map(|g| &g.suffixes)
            .find(|s| &*s.id == id)
            .cloned()
    };
    for id in &flat.readded {
        if flat.removed.contains(id) {
            continue;
        }
        if let (Some(made), Some(defined)) = (suffix(&spec, id), suffix(base, id))
            && (made.stay != defined.stay
                || (!base.keeps_conditions && (made.when != defined.when || made.inapt != defined.inapt)))
        {
            flat.ambiguous.push(Arc::clone(id));
        }
    }
    flat.ambiguous.sort_unstable();
    (spec, flat)
}

fn changed(cx: &mut Cx<'_>, name: &str) {
    if engine::base(cx.editor(), name).is_some() {
        engine::reapply(cx, name);
        return;
    }
    for generator in generators(cx.editor()) {
        (generator.changed)(cx, name);
    }
}

type Installed = BTreeMap<Arc<str>, Rc<Edit>>;

#[derive(Clone, Default)]
pub struct Registration(Rc<RefCell<Installed>>);

impl Registration {
    pub fn remove(&self, cx: &mut Cx<'_>) {
        let mut warnings = Vec::new();
        for (name, edit) in self.0.take() {
            let ed = cx.editor();
            let defined = engine::base(ed, &name);
            let edits = ed.ext.get_or_default::<Edits>();
            let Some(stack) = edits.menus.get_mut(&name) else {
                continue;
            };
            stack.layers.retain(|layer| !Rc::ptr_eq(&layer.requested, &edit));
            if stack.layers.is_empty() {
                edits.menus.remove(&name);
            } else {
                if defined.is_some() {
                    stack.base = defined;
                }
                resolve_stack(ed, &name, &mut warnings);
            }
            changed(cx, &name);
        }
        for warning in warnings {
            cx.editor().message(warning);
        }
    }
}

/// Malformed init.lua edits fail before installation. Skip invalid scheme entries
/// so an older export still loads. Key conflicts leave unrelated edits intact.
pub fn install_edits(
    cx: &mut Cx<'_>,
    unit: UnitId,
    class: OwnerClass,
    bases: &BTreeMap<Arc<str>, Rc<MenuSpec>>,
    edits: BTreeMap<Arc<str>, Edit>,
) -> Result<Registration, String> {
    let mut warnings = Vec::new();
    let mut checked = BTreeMap::new();
    let mut known = BTreeMap::new();
    let owners = Owners::of(cx.editor());
    for (name, mut edit) in edits {
        let ed = cx.editor();
        let base = bases.get(&name).cloned().or_else(|| engine::base(ed, &name));
        if let Some(base) = &base {
            let mut before = (**base).clone();
            for prior in layers(ed, &name).iter().take_while(|layer| layer.class <= class) {
                prior.accepted.apply(&mut before);
            }
            if class == OwnerClass::Scheme {
                edit.drop_problems(&before, base, &ed.reg.commands, &owners, &mut warnings);
            } else if let Some((_, problem)) = edit
                .problems(&before, base, &ed.reg.commands, &owners)
                .into_iter()
                .next()
            {
                return Err(problem);
            }
        } else if class != OwnerClass::Scheme {
            return Err(format!("no menu {name}"));
        }
        known.insert(Arc::clone(&name), base);
        checked.insert(name, Rc::new(edit));
    }
    for (name, edit) in &checked {
        let ed = cx.editor();
        let stack = ed
            .ext
            .get_or_default::<Edits>()
            .menus
            .entry(Arc::clone(name))
            .or_default();
        stack.base = known.remove(name).flatten();
        let at = stack.layers.partition_point(|layer| layer.class <= class);
        stack.layers.insert(
            at,
            Layer {
                class,
                requested: Rc::clone(edit),
                accepted: Rc::clone(edit),
            },
        );
        resolve_stack(ed, name, &mut warnings);
        changed(cx, name);
    }
    let registered = Registration(Rc::new(RefCell::new(checked)));
    for warning in warnings {
        cx.editor().message(warning);
    }
    let undo = registered.clone();
    Registrar::new(cx.editor(), unit, class).record(move |cx| undo.remove(cx));
    Ok(registered)
}

impl Edit {
    fn problems(
        &self,
        spec: &MenuSpec,
        base: &MenuSpec,
        commands: &Commands,
        owners: &Owners,
    ) -> Vec<(Arc<str>, String)> {
        let mut out = Vec::new();
        if self.detail.is_some_and(|d| !(1..=MAX_DETAIL).contains(&d)) {
            out.push((
                Arc::from(""),
                format!("menu {}: detail must be 1–{MAX_DETAIL}", spec.name),
            ));
        }
        for (id, change) in &self.entries {
            if let Err(problem) = self.entry_problem(spec, base, commands, owners, id, change.as_ref()) {
                out.push((Arc::clone(id), problem));
            }
        }
        out
    }

    fn entry_problem(
        &self,
        spec: &MenuSpec,
        base: &MenuSpec,
        commands: &Commands,
        owners: &Owners,
        id: &Arc<str>,
        change: Option<&Change>,
    ) -> Result<(), String> {
        if id.is_empty() {
            return Err(format!("menu {}: an entry needs an id", spec.name));
        }
        let current = spec.entries().find(|e| e.id == id);
        let Some(change) = change else {
            // An exported scheme can already contain the removal in init.lua.
            return if current.is_some() || base.entries().any(|e| e.id == id) {
                Ok(())
            } else {
                Err(missing(spec, id))
            };
        };
        let adds = change.key.is_some() && change.text.is_some();
        if current.is_none() && !adds {
            return Err(missing(spec, id));
        }
        if change.detail.is_some_and(|d| d > MAX_DETAIL) {
            return Err(format!("{} in {}: detail must be 0–{MAX_DETAIL}", id, spec.name));
        }
        if let Some(key) = &change.key
            && !parse_keys(key).is_ok_and(|k| !k.keys().is_empty())
        {
            return Err(format!("{key} is not a key for {id} in {}", spec.name));
        }
        if current.is_some_and(|e| e.action.is_none()) && (change.action.is_some() || change.places()) {
            return Err(format!(
                "{id} in {} is an argument, it takes key, text and detail",
                spec.name
            ));
        }
        let command = match &change.action {
            Some(SuffixAction::Command(name)) => Some(name),
            None if current.is_none() => Some(id),
            _ => None,
        };
        let unchanged = |name: &str| {
            current.is_some_and(|e| matches!(e.action, Some(SuffixAction::Command(c)) if &**c == name))
        };
        if let Some(name) = command
            && commands.id(name).is_none()
            && !unchanged(name)
        {
            return Err(if change.action.is_none() {
                missing(spec, id)
            } else {
                let names = commands
                    .iter()
                    .filter(|(_, def)| def.offered())
                    .map(|(_, def)| def.name.as_ref());
                format!(
                    "menu {}: no command {name} for {id} (closest: {})",
                    spec.name,
                    closest(name, names).join(", ")
                )
            });
        }
        if let Some(name) = command
            && !unchanged(name)
        {
            owners.refuse(base, name)?;
        }
        if let Some(GroupRef::Number(n)) = &change.group
            && !(1..=spec.groups.len()).contains(n)
        {
            return Err(format!(
                "menu {}: group {n} for {id}, the menu has {} groups",
                spec.name,
                spec.groups.len()
            ));
        }
        self.check_after(spec, id, change)?;
        Ok(())
    }

    fn check_after(&self, spec: &MenuSpec, id: &Arc<str>, change: &Change) -> Result<(), String> {
        let mut next = change.after.as_ref();
        let mut visited = FxHashSet::default();
        while let Some(after) = next {
            if !visited.insert(after) || id == after {
                return Err(format!("cyclic after for {id} in {}", spec.name));
            }
            match spec.entries().find(|e| e.id == after) {
                Some(entry) if entry.action.is_some() => break,
                Some(_) => {
                    return Err(format!(
                        "after needs a suffix, {after} in {} is an argument",
                        spec.name
                    ));
                }
                None => {}
            }
            let Some(Some(target)) = self.entries.get(after) else {
                return Err(missing(spec, after));
            };
            next = target.after.as_ref();
        }
        Ok(())
    }

    fn drop_problems(
        &mut self,
        spec: &MenuSpec,
        base: &MenuSpec,
        commands: &Commands,
        owners: &Owners,
        warnings: &mut Vec<String>,
    ) {
        for (id, problem) in self.problems(spec, base, commands, owners) {
            if id.is_empty() {
                self.detail = None;
            } else {
                self.entries.remove(&id);
            }
            warnings.push(format!("{problem} ({}, left out)", self.source));
        }
    }

    pub fn adds_commands(&self, base: &MenuSpec) -> bool {
        self.entries.iter().any(|(id, change)| match change {
            Some(Change {
                action: Some(SuffixAction::Command(command)),
                ..
            }) => !lists(base, command),
            Some(change) => {
                change.action.is_none() && !base.entries().any(|e| e.id == id) && !lists(base, id)
            }
            None => false,
        })
    }

    fn apply(&self, spec: &mut MenuSpec) {
        self.apply_to(spec, None);
    }

    fn apply_to(&self, spec: &mut MenuSpec, mut flat: Option<&mut Flattened>) {
        spec.computed_keys.retain(|id| {
            !self
                .entries
                .get(id)
                .is_some_and(|c| c.as_ref().is_none_or(|c| c.key.is_some()))
        });
        if let Some(detail) = self.detail {
            spec.detail = detail;
        }
        let mut pending = self.entries.clone();
        let mut gone = FxHashSet::default();
        let mut moving = Vec::new();
        let mut readded = Vec::new();
        let mut update = |id: &Arc<str>,
                          key: &mut Arc<str>,
                          text: &mut Arc<str>,
                          detail: &mut u8,
                          action: Option<&mut SuffixAction>| {
            let Some(change) = pending.remove(id) else {
                return;
            };
            let Some(change) = change else {
                gone.insert(Arc::clone(id));
                return;
            };
            // Re-adding a removed suffix must not inherit its old fields.
            if action.is_some()
                && let Some(flat) = flat.as_deref_mut()
                && flat.removed.remove(id)
            {
                flat.readded.insert(Arc::clone(id));
                readded.push((Arc::clone(id), change));
                return;
            }
            if let Some(target) = action {
                if change.places() {
                    moving.push((Arc::clone(id), change.group.clone(), change.after.clone()));
                }
                if let Some(new) = change.action {
                    *target = new;
                }
            }
            if let Some(k) = change.key {
                *key = k;
            }
            if let Some(t) = change.text {
                *text = t;
            }
            if let Some(d) = change.detail {
                *detail = d;
            }
        };
        for s in &mut spec.switches {
            update(&s.id, &mut s.key, &mut s.desc, &mut s.detail, None);
        }
        for o in &mut spec.options {
            update(&o.id, &mut o.key, &mut o.desc, &mut o.detail, None);
        }
        for s in spec.groups.iter_mut().flat_map(|g| &mut g.suffixes) {
            update(&s.id, &mut s.key, &mut s.desc, &mut s.detail, Some(&mut s.action));
        }
        let mut placing: FxHashMap<Arc<str>, Moving> = FxHashMap::default();
        for (id, group, after) in moving {
            for g in &mut spec.groups {
                if let Some(i) = g.suffixes.iter().position(|s| s.id == id) {
                    let suffix = g.suffixes.remove(i);
                    placing.insert(id, Moving { suffix, group, after });
                    break;
                }
            }
        }
        for (id, change) in readded {
            for g in &mut spec.groups {
                g.suffixes.retain(|s| s.id != id);
            }
            let (group, after) = (change.group.clone(), change.after.clone());
            if let Some(suffix) = change.suffix(Arc::clone(&id)) {
                placing.insert(id, Moving { suffix, group, after });
            }
        }
        if let Some(flat) = flat.as_deref_mut() {
            flat.placed.extend(placing.keys().cloned());
            flat.placed.extend(
                pending
                    .iter()
                    .filter(|(_, c)| c.is_some())
                    .map(|(id, _)| Arc::clone(id)),
            );
        }
        // Additions and moves go in before removals, so one can follow an entry this edit removes.
        // An exported addition can follow another addition in the same table.
        loop {
            let waits = |after: Option<&Arc<str>>| {
                after.is_some_and(|a| pending.contains_key(a) || placing.contains_key(a))
            };
            let added: Vec<_> = pending
                .iter()
                .filter(|(_, c)| !waits(c.as_ref().and_then(|c| c.after.as_ref())))
                .map(|(id, _)| Arc::clone(id))
                .collect();
            let moved: Vec<_> = placing
                .iter()
                .filter(|(_, moving)| !waits(moving.after.as_ref()))
                .map(|(id, _)| Arc::clone(id))
                .collect();
            if added.is_empty() && moved.is_empty() {
                break;
            }
            for id in added {
                if let Some(Some(change)) = pending.remove(&id) {
                    change.add(spec, id);
                }
            }
            for id in moved {
                if let Some(m) = placing.remove(&id) {
                    place(spec, m.suffix, m.group.as_ref(), m.after.as_deref());
                }
            }
        }
        // Even an invalid `after` mustn't lose a moved suffix.
        for (_, m) in placing {
            place(spec, m.suffix, m.group.as_ref(), None);
        }
        match flat {
            Some(flat) => flat.removed.extend(gone),
            None if !gone.is_empty() => {
                spec.switches.retain(|s| !gone.contains(&s.id));
                spec.options.retain(|o| !gone.contains(&o.id));
                for group in &mut spec.groups {
                    group.suffixes.retain(|s| !gone.contains(&s.id));
                }
            }
            None => {}
        }
        if !spec.computed_keys.is_empty() {
            assign_free_keys(spec);
        }
    }

    // Check the final assignment so swaps are simultaneous. Rejecting one change can
    // restore a key that clashes elsewhere. Each pass drops at least one assignment.
    fn refuse_clashes(
        &mut self,
        before: &MenuSpec,
        sources: &FxHashMap<Arc<str>, Arc<str>>,
        warnings: &mut Vec<String>,
    ) {
        let old: FxHashMap<_, _> = before.entries().map(|e| (e.id, (e.key, e.detail))).collect();
        let apart = |a: &str, b: &str| {
            before
                .apart
                .iter()
                .any(|(x, y)| (&**x == a && &**y == b) || (&**x == b && &**y == a))
        };
        loop {
            let mut after = before.clone();
            self.apply(&mut after);
            let change = |e: &Entry<'_>| self.entries.get(e.id).and_then(Option::as_ref);
            let rekeyed = |e: &Entry<'_>| {
                change(e).is_some_and(|c| c.key.is_some()) && old.get(e.id).is_none_or(|(k, _)| *k != e.key)
            };
            let revealed = |e: &Entry<'_>| {
                change(e).is_some_and(|c| c.detail.is_some())
                    && old.get(e.id).is_some_and(|(_, d)| *d == 0)
                    && e.detail != 0
            };
            let changed = |e: &Entry<'_>| rekeyed(e) || revealed(e);
            let mut rows: Vec<_> = after
                .entries()
                .filter(|e| !(after.omits_hidden && e.detail == 0))
                .collect();
            rows.sort_by_key(changed);
            let mut seen: Vec<(Vec<Key>, Entry<'_>)> = Vec::new();
            let mut conflict = None;
            for row in rows {
                let Ok(key) = parse_keys(row.key) else { continue };
                let key = key.keys();
                let clashes = |(other_key, other): &&(Vec<Key>, Entry<'_>)| {
                    let shared = key == other_key.as_slice();
                    (key.starts_with(other_key) || other_key.starts_with(key))
                        && !apart(row.id, other.id)
                        // The engine shows the first of a key's conditional suffixes that holds.
                        && !(shared
                            && row.action.is_some()
                            && other.action.is_some()
                            && (row.conditional || other.conditional))
                };
                if changed(&row)
                    && let Some((_, other)) = seen.iter().find(clashes)
                {
                    let source = if changed(other) {
                        &*self.source
                    } else {
                        sources.get(other.id).unwrap_or(&before.source).as_ref()
                    };
                    warnings.push(format!(
                        "menu {}: {} for {} ({}) clashes with {} ({source})",
                        before.name, row.key, row.id, self.source, other.id
                    ));
                    conflict = Some((Arc::clone(row.id), rekeyed(&row)));
                    break;
                }
                seen.push((key.to_vec(), row));
            }
            let Some((id, rekeyed)) = conflict else { break };
            if old.contains_key(&id) {
                if let Some(Some(change)) = self.entries.get_mut(&id) {
                    if rekeyed {
                        change.key = None;
                    } else {
                        change.detail = None;
                    }
                }
            } else {
                self.entries.remove(&id);
            }
        }
    }
}

impl Change {
    fn add(self, spec: &mut MenuSpec, id: Arc<str>) {
        let (group, after) = (self.group.clone(), self.after.clone());
        if let Some(suffix) = self.suffix(id) {
            place(spec, suffix, group.as_ref(), after.as_deref());
        }
    }

    fn suffix(self, id: Arc<str>) -> Option<Suffix> {
        let (Some(key), Some(desc)) = (self.key, self.text) else {
            return None;
        };
        let action = self
            .action
            .unwrap_or_else(|| SuffixAction::Command(Arc::clone(&id)));
        Some(Suffix {
            id,
            key,
            desc,
            action,
            detail: self.detail.unwrap_or(DEFAULT_DETAIL),
            stay: false,
            when: None,
            inapt: None,
        })
    }
}

struct Moving {
    suffix: Suffix,
    group: Option<GroupRef>,
    after: Option<Arc<str>>,
}

fn place(spec: &mut MenuSpec, suffix: Suffix, group: Option<&GroupRef>, after: Option<&str>) {
    let after = after.and_then(|a| {
        spec.groups.iter().enumerate().find_map(|(g, group)| {
            group
                .suffixes
                .iter()
                .position(|s| &*s.id == a)
                .map(|i| (g, i + 1))
        })
    });
    let (g, at) = after.unwrap_or_else(|| {
        let found = match group {
            None => spec.groups.len().checked_sub(1),
            Some(GroupRef::Number(n)) => n.checked_sub(1).filter(|g| *g < spec.groups.len()),
            Some(GroupRef::Title(title)) => spec.groups.iter().position(|g| &g.title == title),
        };
        let g = found.unwrap_or_else(|| {
            let title = match group {
                Some(GroupRef::Title(title)) => Arc::clone(title),
                _ => Arc::from(""),
            };
            spec.groups.push(Group {
                title,
                suffixes: Vec::new(),
                when: None,
                inapt: None,
            });
            spec.groups.len() - 1
        });
        (g, spec.groups[g].suffixes.len())
    });
    spec.groups[g].suffixes.insert(at, suffix);
}

// Reserve pinned letters before assigning newly discovered choices. Keep the fallback
// in sync with the scheme page's column function.
fn assign_free_keys(spec: &mut MenuSpec) {
    let mut taken: FxHashSet<_> = spec
        .entries()
        .filter(|e| !spec.computed_keys.contains(e.id))
        .map(|e| Arc::clone(e.key))
        .collect();
    for suffix in spec.groups.iter_mut().flat_map(|g| &mut g.suffixes) {
        if !spec.computed_keys.contains(&suffix.id) || taken.insert(Arc::clone(&suffix.key)) {
            continue;
        }
        if let Some(key) = suffix
            .desc
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .chain("0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".chars())
            .map(|c| Arc::from(c.to_string()))
            .find(|k| taken.insert(Arc::clone(k)))
        {
            suffix.key = key;
        }
    }
}

fn missing(spec: &MenuSpec, id: &str) -> String {
    let names = closest(id, spec.entries().map(|e| e.id.as_ref()));
    format!("no entry {id} in {} (closest: {})", spec.name, names.join(", "))
}

pub fn closest<'a>(name: &str, names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut ranked: Vec<_> = names.map(|n| (distance(name, n), n)).collect();
    ranked.sort_unstable();
    ranked.into_iter().take(3).map(|(_, n)| n).collect()
}

fn distance(a: &str, b: &str) -> usize {
    let mut row: Vec<_> = (0..=b.chars().count()).collect();
    for x in a.chars() {
        let mut diagonal = row[0];
        row[0] += 1;
        for (j, y) in b.chars().enumerate() {
            let v = (diagonal + usize::from(x != y)).min(1 + row[j].min(row[j + 1]));
            diagonal = std::mem::replace(&mut row[j + 1], v);
        }
    }
    row.last().copied().unwrap_or_default()
}
