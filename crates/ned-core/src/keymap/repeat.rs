// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A binding's repeat rule overrides its command's group. Group keys continue
//! with the command's own group unless the row ends the repeat.
//! Commands chosen by name must opt in through `group_when_named`. Lua and menu calls start no repeat.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{InvocationId, KeymapId, UnitId};
use ned_display::{Key, KeyCode, Mods};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::map::{Binding, CommandCall};
use super::sets;
use super::source::Noted;
use super::transient::{Keep, Transient, TransientId, pop_transient, push_repeat};
use crate::command::def::{CmdError, CmdOutcome};
use crate::command::dispatch::{CommandEnd, PostInvocationHook};
use crate::command::invocation::{Invocation, InvokeOrigin};
use crate::cx::Cx;
use crate::editor::{Editor, RouteChange};
use crate::option::OptType;
use crate::registry::{OwnerClass, RegisterError, Registrar};

crate::declare_options! {
    /// How long the keys of a repeat wait for the next one, in seconds. 0, the default, waits
    /// until a key that is not one of them; 2 ends the repeat, and the echo area's `[Repeat with …]`,
    /// after two seconds without a key. A binding's or a group's own `timeout` wins:
    /// `ned.keys.repeats({…}, {timeout = 3})`.
    pub REPEAT_TIMEOUT: f64 = "keys.repeat_timeout", default 0.0, scopes GLOBAL, flags PERSIST,
        type OptType::Number { min: 0.0, max: 3600.0 }, example 2.0;
}

pub const KEYMAP: &str = "repeat-keys";

/// Lua reserves `repeat`, so bindings use `repeats`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Repeat {
    /// Disables even the command's repeat group.
    Off,
    Key {
        /// The key; `None` is the binding's last key without modifiers.
        key: Option<Key>,
        /// How long it waits: `None` follows `keys.repeat_timeout`, zero waits for another key.
        timeout: Option<Duration>,
    },
    Group(GroupId),
}

/// Group ids are never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GroupId(u64);

#[derive(Clone, Debug)]
pub struct GroupDef {
    pub rows: Vec<(Key, Binding)>,
    /// How long its keys wait: `None` follows `keys.repeat_timeout`, zero waits for another key.
    pub timeout: Option<Duration>,
    pub origin: Option<Noted>,
}

impl GroupDef {
    /// Rows that end the repeat cannot start the group.
    fn starters(&self) -> impl Iterator<Item = &Arc<str>> {
        self.rows
            .iter()
            .filter_map(|(_, binding)| call_of(binding))
            .filter(|call| call.repeat != Some(Repeat::Off))
            .map(|call| &call.name)
    }
}

struct Group {
    id: GroupId,
    def: GroupDef,
    class: OwnerClass,
    /// The unit that declared it: a key file's groups hold while the key scheme uses its area.
    unit: UnitId,
}

struct Repeats {
    groups: Vec<Group>,
    /// Each command's group: the one declared last in the highest owner class that has it.
    of_command: FxHashMap<Arc<str>, GroupId>,
    last: u64,
    notes: FxHashMap<InvocationId, CommandCall>,
    active: Option<(TransientId, Option<GroupId>)>,
    keymap: KeymapId,
    unit: UnitId,
}

impl Repeats {
    fn new(keymap: KeymapId, unit: UnitId) -> Repeats {
        Repeats {
            groups: Vec::new(),
            of_command: FxHashMap::default(),
            last: 0,
            notes: FxHashMap::default(),
            active: None,
            keymap,
            unit,
        }
    }

    fn add(&mut self, def: GroupDef, class: OwnerClass, unit: UnitId) -> GroupId {
        self.last += 1;
        let id = GroupId(self.last);
        self.groups.push(Group { id, def, class, unit });
        id
    }

    fn index(&mut self, left_out: &FxHashSet<UnitId>) {
        let mut chosen: FxHashMap<Arc<str>, (GroupId, OwnerClass)> = FxHashMap::default();
        for group in self.groups.iter().filter(|group| !left_out.contains(&group.unit)) {
            for name in group.def.starters() {
                let higher = chosen.get(name).is_some_and(|&(_, class)| class > group.class);
                if !higher {
                    chosen.insert(Arc::clone(name), (group.id, group.class));
                }
            }
        }
        self.of_command = chosen.into_iter().map(|(name, (id, _))| (name, id)).collect();
    }

    fn group(&self, id: GroupId) -> Option<&Group> {
        self.groups.iter().find(|group| group.id == id)
    }

    fn group_of(&self, command: &str) -> Option<&Group> {
        self.group(*self.of_command.get(command)?)
    }
}

fn call_of(binding: &Binding) -> Option<&CommandCall> {
    match binding {
        Binding::Command(call) => Some(call),
        Binding::When(inner, _) => call_of(inner),
        _ => None,
    }
}

fn in_group(binding: &Binding, id: GroupId, of_command: &FxHashMap<Arc<str>, GroupId>) -> Binding {
    match binding {
        Binding::Command(call) if call.repeat != Some(Repeat::Off) => Binding::Command(CommandCall {
            repeat: Some(Repeat::Group(of_command.get(&call.name).copied().unwrap_or(id))),
            ..call.clone()
        }),
        Binding::When(inner, condition) => {
            Binding::When(Box::new(in_group(inner, id, of_command)), condition.clone())
        }
        other => other.clone(),
    }
}

pub(crate) fn reindex(ed: &mut Editor) {
    let Some(repeats) = ed.ext.get::<Repeats>() else {
        return;
    };
    let units: FxHashSet<UnitId> = repeats.groups.iter().map(|group| group.unit).collect();
    let left_out: FxHashSet<UnitId> = units
        .into_iter()
        .filter(|&unit| sets::left_out(ed, unit))
        .collect();
    if let Some(repeats) = ed.ext.get_mut::<Repeats>() {
        repeats.index(&left_out);
    }
}

/// Groups supply the repeat rule and timeout. A row can only opt out with `repeats = false`.
pub fn declare(reg: &mut Registrar<'_>, def: GroupDef) -> Result<GroupId, RegisterError> {
    if def.rows.is_empty() {
        return Err(RegisterError::Invalid(Arc::from("a repeat group needs a key")));
    }
    for (key, binding) in &def.rows {
        match call_of(binding).map(|call| call.repeat) {
            None => {
                return Err(RegisterError::Invalid(Arc::from(format!(
                    "the repeat group's {key} runs no command"
                ))));
            }
            Some(None | Some(Repeat::Off)) => {}
            Some(Some(_)) => {
                return Err(RegisterError::Invalid(Arc::from(format!(
                    "the repeat group's {key}: a row takes `repeats = false` alone, the group a `timeout`"
                ))));
            }
        }
    }
    let (class, unit) = (reg.class(), reg.unit());
    let Some(repeats) = reg.editor().ext.get_mut::<Repeats>() else {
        return Err(RegisterError::Invalid(Arc::from(
            "repeat groups are not installed",
        )));
    };
    let id = repeats.add(def, class, unit);
    reindex(reg.editor());
    reg.record(move |cx| withdraw(cx, id));
    Ok(id)
}

pub fn withdraw(cx: &mut Cx<'_>, id: GroupId) {
    if let Some(repeats) = cx.editor().ext.get_mut::<Repeats>()
        && repeats.groups.iter().any(|group| group.id == id)
    {
        repeats.groups.retain(|group| group.id != id);
        let active = repeats.active.take_if(|(_, group)| *group == Some(id));
        reindex(cx.editor());
        if let Some((transient, _)) = active {
            pop_transient(cx, transient);
        }
    }
}

/// Save the binding for the repeat hook because two keys for the same command can repeat differently.
pub(crate) fn note_key(ed: &mut Editor, id: InvocationId, call: CommandCall) {
    if let Some(repeats) = ed.ext.get_mut::<Repeats>() {
        repeats.notes.insert(id, call);
    }
}

/// Requests the command's repeat group when chosen by name. The command shares its invocation id
/// with `command.execute`, whose post-invocation hook runs after the prompt has closed.
pub fn group_when_named(ed: &mut Editor, inv: &Invocation) {
    if inv.origin == InvokeOrigin::MetaX
        && let Some(def) = ed.reg.commands.get(inv.command)
        && let Some(repeats) = ed.ext.get::<Repeats>()
        && let Some(&group) = repeats.of_command.get(&def.name)
    {
        let call = CommandCall {
            name: Arc::clone(&def.name),
            args: None,
            prefix: None,
            repeat: Some(Repeat::Group(group)),
        };
        note_key(ed, inv.id, call);
    }
}

pub(crate) fn take_note(ed: &mut Editor, id: InvocationId) -> Option<CommandCall> {
    ed.ext.get_mut::<Repeats>()?.notes.remove(&id)
}

struct Keys {
    rows: Vec<(Key, Binding, UnitId)>,
    timeout: Option<Duration>,
    group: Option<GroupId>,
}

struct RepeatHook;

impl PostInvocationHook for RepeatHook {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let outcome = &ended.outcome;
        let ed = cx.editor();
        let call = take_note(ed, inv.id);
        // A background command can finish after another command has taken over the keys.
        if !repeats_after(outcome)
            || !matches!(inv.origin, InvokeOrigin::Key | InvokeOrigin::Macro)
            || ended.overtaken
            || ended.last_in(ed).is_none()
        {
            return;
        }
        let (Some(&key), Some(repeats)) = (inv.keys.keys().last(), ed.ext.get::<Repeats>()) else {
            return;
        };
        let group_keys = |id: Option<GroupId>| -> Option<Keys> {
            let group = repeats.group(id?)?;
            let rows = group.def.rows.iter();
            let rows = rows.map(|(key, binding)| {
                (
                    *key,
                    in_group(binding, group.id, &repeats.of_command),
                    repeats.unit,
                )
            });
            Some(Keys {
                rows: rows.collect(),
                timeout: group.def.timeout,
                group: Some(group.id),
            })
        };
        let keys = match call.as_ref().and_then(|call| call.repeat) {
            Some(Repeat::Off) => None,
            Some(Repeat::Key { key: named, timeout }) => call.map(|call| {
                let key = named.unwrap_or_else(|| basic(key));
                let again = CommandCall {
                    repeat: Some(Repeat::Key {
                        key: Some(key),
                        timeout,
                    }),
                    ..call
                };
                Keys {
                    rows: vec![(key, Binding::Command(again), repeats.unit)],
                    timeout,
                    group: None,
                }
            }),
            Some(Repeat::Group(id)) => group_keys(Some(id)),
            None => {
                let name = ed.reg.commands.get(inv.command).map(|def| &def.name);
                group_keys(name.and_then(|name| repeats.of_command.get(name).copied()))
            }
        };
        if let Some(keys) = keys {
            start(cx, inv, keys);
        }
    }
}

/// Keep reverse motion available after a user error such as reaching the last result.
fn repeats_after(outcome: &CmdOutcome) -> bool {
    matches!(outcome, Ok(_) | Err(CmdError::User(_) | CmdError::UserLiteral(_)))
}

fn timeout_of(ed: &Editor, inv: &Invocation, declared: Option<Duration>) -> Option<Duration> {
    let wait = declared.unwrap_or_else(|| {
        let seconds = crate::option::opt(ed, REPEAT_TIMEOUT, inv.buffer, inv.view);
        Duration::try_from_secs_f64(seconds).unwrap_or_default()
    });
    (!wait.is_zero()).then_some(wait)
}

fn start(cx: &mut Cx<'_>, inv: &Invocation, keys: Keys) {
    let timeout = timeout_of(cx.editor(), inv, keys.timeout);
    let echo = echo_of(cx.editor(), &keys.rows);
    let Some(repeats) = cx.editor().ext.get_mut::<Repeats>() else {
        return;
    };
    let (map, active) = (repeats.keymap, repeats.active.take());
    if let Some((active, _)) = active {
        pop_transient(cx, active);
    }
    let ed = cx.editor();
    let Some(km) = ed.reg.keymaps.get_mut(map) else {
        return;
    };
    let old: SmallVec<[Key; 8]> = km.bindings().map(|(key, _)| *key).collect();
    for key in old {
        km.set(key, OwnerClass::Base, None);
    }
    for (key, binding, unit) in keys.rows {
        km.set(key, OwnerClass::Base, Some((binding, unit)));
    }
    ed.routing_changed(RouteChange::Keymap);
    let id = push_repeat(
        cx,
        inv.id,
        Transient {
            keymap: map,
            keep: Keep::OneShot,
            timeout,
            on_exit: None,
            echo,
        },
    );
    if let Some(repeats) = cx.editor().ext.get_mut::<Repeats>() {
        repeats.active = Some((id, keys.group));
    }
}

fn basic(key: Key) -> Key {
    match key.code() {
        KeyCode::Char(c) => Key::char(lower_case(c)),
        code @ KeyCode::Fn(_) => Key::new(code, Mods::empty()),
    }
}

/// A Unicode lowercase mapping can expand to several characters, which cannot form one key.
fn lower_case(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

fn echo_of(ed: &Editor, rows: &[(Key, Binding, UnitId)]) -> Option<Arc<str>> {
    let mut keys: SmallVec<[Key; 8]> = rows
        .iter()
        .filter(|(_, binding, _)| super::describe::binding_offered(ed, binding))
        .map(|(key, _, _)| *key)
        .collect();
    if keys.is_empty() {
        return None;
    }
    keys.sort_unstable();
    keys.dedup();
    let listed: Vec<String> = keys.iter().map(Key::to_string).collect();
    let repeat = format!("Repeat with {}", listed.join(", "));
    let shown = ed
        .focused_frame()
        .and_then(|f| ed.frames.get(f))
        .and_then(|f| f.echo.message.as_deref());
    Some(Arc::from(match shown {
        Some(message) => format!("{message} [{repeat}]"),
        None => repeat,
    }))
}

pub fn keys_after(ed: &Editor, repeat: Option<Repeat>, command: &str, key: Key) -> Vec<Key> {
    let repeats = ed.ext.get::<Repeats>();
    let group = match repeat {
        Some(Repeat::Off) => return Vec::new(),
        Some(Repeat::Key { key: named, .. }) => return vec![named.unwrap_or_else(|| basic(key))],
        Some(Repeat::Group(id)) => repeats.and_then(|r| r.group(id)),
        None => repeats.and_then(|r| r.group_of(command)),
    };
    let mut keys: Vec<Key> = group
        .map(|group| group.def.rows.iter().map(|(key, _)| *key).collect())
        .unwrap_or_default();
    keys.sort_unstable();
    keys.dedup();
    keys
}

pub fn group_of<'e>(ed: &'e Editor, command: &str) -> Option<&'e GroupDef> {
    ed.ext.get::<Repeats>()?.group_of(command).map(|group| &group.def)
}

#[derive(Debug)]
pub struct Listed<'e> {
    pub commands: Vec<Arc<str>>,
    pub def: &'e GroupDef,
    pub class: OwnerClass,
    pub unit: UnitId,
}

/// Preserve declaration order so exporting and reloading keeps each command in the same group.
pub fn groups(ed: &Editor) -> Vec<Listed<'_>> {
    let Some(repeats) = ed.ext.get::<Repeats>() else {
        return Vec::new();
    };
    repeats
        .groups
        .iter()
        .filter_map(|group| {
            let mut commands: Vec<Arc<str>> = repeats
                .of_command
                .iter()
                .filter(|&(_, &id)| id == group.id)
                .map(|(name, _)| Arc::clone(name))
                .collect();
            commands.sort_unstable();
            (!commands.is_empty()).then_some(Listed {
                commands,
                def: &group.def,
                class: group.class,
                unit: group.unit,
            })
        })
        .collect()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let keymap = reg.keymap(KEYMAP);
    let unit = reg.unit();
    reg.extension(Repeats::new(keymap, unit));
    reg.post_invocation(Rc::new(RepeatHook));
    Ok(())
}
