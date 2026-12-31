// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Export the active bindings as a Lua scheme. Keep the shared files underneath
//! conditional rows and let the loader apply the leaders to the original keys.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::KeymapId;
use ned_core::AsyncCx;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation,
};
use ned_core::editor::Editor;
use ned_core::event::EventKind;
use ned_core::files::visit::abbreviate;
use ned_core::keymap::map::{BoundSlot, CommandCall, Keymap, PrefixScale, Slot};
use ned_core::keymap::sets::{is_core_unit, is_set_unit};
use ned_core::keymap::source::{SCHEME_WRITTEN, SCHEMES_DIR, is_scheme_name};
use ned_core::keymap::{Binding, Predicate, Repeat, describe, map, places, repeat, source};
use ned_core::lua_syntax::{field_name, string_literal as lua_string};
use ned_core::menu::{self, MenuSpec, SuffixAction};
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::value::Value;
use ned_platform::dirs::Dirs;
use ned_platform::fs::Bytes;

use crate::help::lua_ls::{Kept, save_keeping_backup};

pub const EXPORT: &str = "keys.export";

#[derive(Clone, Debug, Default)]
pub struct SchemeFields {
    /// The menus in effect, including unopened templates read outside the editor borrow.
    pub menus: String,
    pub layers: Option<Value>,
    pub initial_states: Option<Value>,
    pub states: Option<Value>,
    /// The scheme's values of options the user left at their default (`options`).
    pub options: Option<Value>,
    pub areas: Option<Value>,
    pub replace: Option<Value>,
    pub displaced: Option<Value>,
}

impl SchemeFields {
    pub fn from_value(value: &Value) -> SchemeFields {
        let Value::Map(fields) = value else {
            return SchemeFields::default();
        };
        let field = |name: &str| fields.get(name).filter(|v| !matches!(v, Value::Nil)).cloned();
        SchemeFields {
            menus: String::new(),
            layers: field("layers"),
            initial_states: field("initial_states"),
            states: field("states"),
            options: field("options"),
            areas: field("areas"),
            replace: field("replace"),
            displaced: field("displaced"),
        }
    }
}

struct Row {
    keys: String,
    lua: Result<String, &'static str>,
}

/// Fails on a cyclic prefix or a scheme field Lua cannot represent.
pub fn scheme_text(ed: &Editor, source: &str, fields: &SchemeFields) -> Result<String, CmdError> {
    render(ed, source, fields).map(|(text, _)| text)
}

fn render(ed: &Editor, source: &str, fields: &SchemeFields) -> Result<(String, Vec<String>), CmdError> {
    let mut maps: Vec<(&str, &Keymap)> = places::public(ed).map(|(_, km)| (&*km.name, km)).collect();
    maps.sort_unstable_by_key(|(name, _)| *name);
    let mut out = header(source, fields)?;
    let mut bound = Vec::new();
    let mut omitted = Vec::new();
    let mut core = String::new();
    out.push_str("  maps = {\n");
    for (name, km) in maps {
        let mut rows = collect(ed, km, |map, at, slot| {
            chosen(ed, map, at, slot, fields.areas.is_some())
        })?;
        if let Some(Value::Map(maps)) = &fields.displaced
            && let Some(Value::Map(under)) = maps.get(name)
        {
            for (keys, binding) in under.iter() {
                if !rows.iter().any(|row| row.keys == keys.as_ref()) {
                    rows.push(Row {
                        keys: keys.to_string(),
                        lua: value_lua(binding).map_err(|_| "an anonymous function cannot be exported"),
                    });
                }
            }
            rows.sort_by(|a, b| a.keys.cmp(&b.keys));
        }
        // Read the base slots even under an override of a key or its prefix.
        let shared = collect(ed, km, |_, _, slot| match slot.get(OwnerClass::Base) {
            Some((binding, unit))
                if is_core_unit(ed, *unit) || (fields.areas.is_some() && is_set_unit(ed, *unit)) =>
            {
                vec![binding]
            }
            _ => Vec::new(),
        })?;
        // A scheme can override a built-in place, but cannot declare a package's mode map.
        let include = if ed.reg.modes.id(name).is_some() {
            places::description(name).is_some()
        } else {
            places::independent(ed, name) || !rows.is_empty()
        };
        if include {
            bound.push(km);
        }
        if rows.is_empty() && shared.is_empty() {
            continue;
        }
        for row in shared {
            let lua = row.lua.map_err(CmdError::user)?;
            let _ = writeln!(
                core,
                "-- scheme.maps[{}][{}] = {lua}",
                lua_string(name),
                lua_string(&row.keys)
            );
        }
        let _ = writeln!(out, "    [{}] = {{", lua_string(name));
        for row in rows {
            write_row(&mut out, name, &row, &mut omitted);
        }
        out.push_str("    },\n");
    }
    out.push_str("  },\n");
    out.push_str(&fields.menus);
    out.push_str(&repeats(ed, &mut omitted));
    out.push_str(&keymaps(ed, &bound));
    out.push_str("}\n\n");
    if !core.is_empty() {
        out.push_str(
            "-- Every scheme starts from the core keys (keys/core.lua) and may replace or hide them.\n\
                      -- The selected areas supply their shared keys at the same priority as before.\n\
                      -- Uncomment a row to change it in this scheme. Use false to hide a key.\n",
        );
        out.push_str(&core);
        out.push('\n');
    }
    out.push_str("return scheme\n");
    Ok((out, omitted))
}

/// Use source labels because the current branch or option value can change.
/// Keep removals in place so later entries can still refer to them.
fn menus(core: &AsyncCx) -> Result<String, CmdError> {
    let bases = menu::edit::templates(core, None)?;
    core.update(|cx| {
        for base in bases.values() {
            menu::edit::prepare_generated(cx.editor(), &base.name, |_| (**base).clone());
        }
    })?;
    core.read(|r| {
        let mut out = String::from("  menus = {\n");
        for (name, base) in bases {
            let (spec, flat) = menu::edit::flattened(r.editor(), &base);
            if let Some(id) = flat.ambiguous.first() {
                return Err(ambiguous(&name, &spec, id));
            }
            let removed = &flat.removed;
            let _ = writeln!(
                out,
                "    [{}] = {{ detail = {}, entries = {{",
                lua_string(&name),
                spec.detail
            );
            let kept = |id: &str| !removed.contains(id) || base.entries().any(|e| &**e.id == id);
            for entry in spec.entries() {
                if removed.contains(entry.id) {
                    if kept(entry.id) {
                        let _ = writeln!(out, "      [{}] = false,", lua_string(entry.id));
                    }
                    continue;
                }
                let _ = write!(
                    out,
                    "      [{}] = {{ key = {}, text = {}",
                    lua_string(entry.id),
                    lua_string(entry.key),
                    lua_string(entry.text)
                );
                match entry.action {
                    Some(SuffixAction::Command(cmd)) => {
                        let _ = write!(out, ", command = {}", lua_string(cmd));
                    }
                    Some(SuffixAction::Menu(name)) => {
                        let _ = write!(out, ", menu = {}", lua_string(name));
                    }
                    Some(SuffixAction::Call(_)) | None => {}
                }
                let original = base.entries().find(|e| e.id == entry.id);
                if entry.detail != menu::DEFAULT_DETAIL || original.is_some_and(|e| e.detail != entry.detail)
                {
                    let _ = write!(out, ", detail = {}", entry.detail);
                }
                if flat.placed.contains(entry.id)
                    && let Some((g, i)) = spec.groups.iter().enumerate().find_map(|(g, group)| {
                        group
                            .suffixes
                            .iter()
                            .position(|s| &s.id == entry.id)
                            .map(|i| (g, i))
                    })
                {
                    let group = &spec.groups[g];
                    if spec
                        .groups
                        .iter()
                        .filter(|other| other.title == group.title)
                        .count()
                        == 1
                    {
                        let _ = write!(out, ", group = {}", lua_string(&group.title));
                    } else {
                        let _ = write!(out, ", group = {}", g + 1);
                    }
                    if let Some(previous) = group.suffixes[..i].iter().rev().find(|s| kept(&s.id)) {
                        let _ = write!(out, ", after = {}", lua_string(&previous.id));
                    }
                }
                out.push_str(" },\n");
            }
            out.push_str("    } },\n");
        }
        out.push_str("  },\n");
        Ok(out)
    })?
}

// Reusing a removed id would restore fields the export can't encode, such as a condition.
fn ambiguous(name: &str, spec: &MenuSpec, id: &str) -> CmdError {
    let target = spec
        .groups
        .iter()
        .flat_map(|g| &g.suffixes)
        .find(|s| &*s.id == id)
        .and_then(|s| match &s.action {
            SuffixAction::Command(cmd) => Some(format!("command = {}", lua_string(cmd))),
            SuffixAction::Menu(menu) => Some(format!("menu = {}", lua_string(menu))),
            SuffixAction::Call(_) => None,
        });
    let fix = target.map_or_else(String::new, |t| format!(" with {t}"));
    CmdError::user(format!(
        "Cannot export menu {name}: {id} is added back after a removal, and loaded from the file it \
         would get its definition's condition back; add it back under a new id{fix}"
    ))
}

/// Only export repeat groups that a scheme change would lose. Core and user groups survive.
fn repeats(ed: &Editor, omitted: &mut Vec<String>) -> String {
    let from_area = |unit| is_set_unit(ed, unit) && !is_core_unit(ed, unit);
    let groups: Vec<_> = repeat::groups(ed)
        .into_iter()
        .filter(|group| {
            group.class == OwnerClass::Scheme || (group.class == OwnerClass::Base && from_area(group.unit))
        })
        .collect();
    if groups.is_empty() {
        return String::new();
    }
    let mut out = String::from("  repeats = {\n");
    for group in groups {
        let start = out.len();
        let before = omitted.len();
        for (key, binding) in &group.def.rows {
            write_row(
                &mut out,
                "repeats",
                &Row {
                    keys: key.to_string(),
                    lua: binding_lua(ed, binding, "repeats", &key.to_string()),
                },
                omitted,
            );
        }
        if omitted.len() - before == group.def.rows.len() {
            continue;
        }
        out.insert_str(start, "    {\n");
        if let Some(timeout) = group.def.timeout {
            let _ = writeln!(out, "      timeout = {},", timeout.as_secs_f64());
        }
        out.push_str("    },\n");
    }
    out.push_str("  },\n");
    out
}

fn write_row(out: &mut String, map: &str, row: &Row, omitted: &mut Vec<String>) {
    let keys = lua_string(&row.keys);
    match &row.lua {
        Ok(lua) => {
            let _ = writeln!(out, "      [{keys}] = {lua},");
        }
        Err(why) => {
            let _ = writeln!(out, "      -- Omitted [{keys}]: {why}");
            omitted.push(format!("{map} {} ({why})", row.keys));
        }
    }
}

fn header(source: &str, fields: &SchemeFields) -> Result<String, CmdError> {
    let mut out = format!(
        "-- Exported by `keys.export` from {source}. Choose this file with `keys.scheme`.\n\
         -- Edit it freely. Exporting again keeps this file as a backup.\n\
         -- For a key with choices, the first matching binding wins.\n\
         -- Edit each menu by entry id in menus. Use false to remove a row.\n\
         --\n\
         -- Keys set at run time (change these in init.lua)\n\
         --   Bind shared menu keys with ned.keymap.set(\"menu\", key, command).\n\
         --   Change a Git menu letter with ned.menus.edit. Find the entries in require(\"ned.git.menus\").\n\
         --   Set keys.key_hints_page_key to open paging in key hints, keys.key_hints_next_key\n\
         --   and keys.key_hints_previous_key to turn pages.\n\
         --   Group repeat keys with ned.keys.repeats and set keys.repeat_timeout.\n\
         --   List single keys in keys.interrupt_keys to stop busy work. Messages show the first.\n\
         --   In Rescue, w writes copies, k keeps waiting, q quits without saving. These are fixed\n\
         --   so the window can act even when the editor cannot read its keymaps.\n\
         local scheme = {{\n  \
           doc = {doc},\n",
        doc = lua_string(&format!("The keys exported from {source}."))
    );
    for (name, value) in [
        ("areas", &fields.areas),
        ("replace", &fields.replace),
        ("initial_states", &fields.initial_states),
        ("states", &fields.states),
        ("layers", &fields.layers),
        ("options", &fields.options),
    ] {
        if let Some(value) = value {
            let lua =
                field_lua(value).map_err(|why| CmdError::user(format!("Cannot export {name}: {why}")))?;
            let _ = writeln!(out, "  {name} = {lua},");
        }
    }
    Ok(out)
}

fn keymaps(ed: &Editor, bound: &[&Keymap]) -> String {
    let mut out = String::new();
    for km in bound {
        let mut spec = Vec::with_capacity(2);
        if !km.doc.is_empty() {
            spec.push(format!("doc = {}", lua_string(&km.doc)));
        }
        let modes = &ed.reg.modes;
        let mode = modes.id(&km.name).and_then(|id| modes.get(id));
        let inherited = mode.and_then(|m| modes.get(m.parent?)).map(|m| m.keymap);
        if km.parents.as_slice() != inherited.as_slice() {
            let parents: Vec<String> = km
                .parents
                .iter()
                .filter_map(|id| ed.reg.keymaps.name_of(*id))
                .map(|name| lua_string(name))
                .collect();
            spec.push(format!("parents = {{ {} }}", parents.join(", ")));
        }
        if !spec.is_empty() || places::independent(ed, &km.name) {
            let _ = writeln!(out, "    [{}] = {{ {} }},", lua_string(&km.name), spec.join(", "));
        }
    }
    if out.is_empty() {
        return out;
    }
    format!("  keymaps = {{\n{out}  }},\n")
}

fn collect<'a>(
    ed: &'a Editor,
    km: &'a Keymap,
    pick: impl Fn(KeymapId, BoundSlot, &'a Slot) -> Vec<&'a Binding>,
) -> Result<Vec<Row>, CmdError> {
    let mut rows = Vec::new();
    let root = &km.name;
    let mut todo = vec![(km, String::new(), Vec::<KeymapId>::new())];
    while let Some((km, keys, mut path)) = todo.pop() {
        path.push(km.id);
        for (slot_key, slot) in source::slots(km) {
            let bindings = pick(km.id, slot_key, slot);
            let Some(&binding) = bindings.first() else {
                continue;
            };
            let at = match slot_key {
                BoundSlot::Key(key) if keys.is_empty() => key.to_string(),
                BoundSlot::Key(key) => format!("{keys} {key}"),
                _ if !keys.is_empty() => continue,
                BoundSlot::Remap(id) => {
                    let Some(command) = ed.reg.commands.get(id) else {
                        continue;
                    };
                    format!("<remap> <{}>", command.name)
                }
                BoundSlot::Default => "[t]".to_owned(),
                BoundSlot::Printable => "[printable]".to_owned(),
            };
            if let Binding::Prefix(sub) = binding
                && let Some(inner) = internal(ed, *sub)
            {
                if path.contains(sub) {
                    return Err(CmdError::user(format!(
                        "A prefix cycle at {at} cannot be exported"
                    )));
                }
                todo.push((inner, at, path.clone()));
                continue;
            }
            let lua = if bindings.len() == 1 {
                binding_lua(ed, binding, root, &at)
            } else {
                bindings
                    .iter()
                    .map(|b| binding_lua(ed, b, root, &at))
                    .collect::<Result<Vec<_>, _>>()
                    .map(|rows| format!("{{ choices = {{ {} }} }}", rows.join(", ")))
            };
            rows.push(Row { lua, keys: at });
        }
    }
    rows.sort_by(|a, b| a.keys.cmp(&b.keys));
    Ok(rows)
}

/// Keep every reachable override. The selected areas still supply their own fallbacks.
fn chosen<'k>(ed: &Editor, map: KeymapId, at: BoundSlot, slot: &'k Slot, areas: bool) -> Vec<&'k Binding> {
    let mut rows: Vec<&Binding> = Vec::new();
    for (class, binding, unit) in slot.choices() {
        if let Some(source::Noted::At(o)) = map::binding_origin(ed, map, at, class, unit)
            && matches!(&*o.file, "keys.leader" | "keys.leader_alt")
        {
            break;
        }
        if describe::command_of(binding).is_some_and(|name| &**name == "menu.dispatch") {
            break;
        }
        // An implicit prefix can have children from other owners.
        if class == OwnerClass::Base
            && (areas || !is_set_unit(ed, unit) || is_core_unit(ed, unit))
            && (!rows.is_empty() || !matches!(binding, Binding::Prefix(sub) if internal(ed, *sub).is_some()))
        {
            break;
        }
        // Loading the export alongside init.lua can repeat a condition that has already failed.
        if let Binding::When(_, condition) = binding
            && let Some(name) = condition.predicate.name()
            && rows
                .iter()
                .any(|other| matches!(other, Binding::When(_, c) if c.predicate.name() == Some(name)))
        {
            continue;
        }
        rows.push(binding);
        if !matches!(binding, Binding::When(..)) {
            break;
        }
    }
    rows
}

fn internal(ed: &Editor, id: KeymapId) -> Option<&Keymap> {
    ed.reg.keymaps.get(id).filter(|km| km.implicit_prefix)
}

fn binding_lua(ed: &Editor, binding: &Binding, map: &str, keys: &str) -> Result<String, &'static str> {
    let (inner, when) = match binding {
        Binding::When(inner, condition) => (
            &**inner,
            Some(match &condition.predicate {
                Predicate::Named(name, _) => lua_string(name),
                // Embedded schemes provide the same predicates in a fresh editor.
                Predicate::Script(script) => {
                    let origin = script.origin();
                    let path = origin
                        .file
                        .strip_suffix(".lua")
                        .filter(|p| p.starts_with("ned/schemes/"))
                        .ok_or("an anonymous condition cannot be exported")?;
                    let module = lua_string(&path.replace('/', "."));
                    let row = format!(
                        "require({module}).maps[{}][{}]",
                        lua_string(map),
                        lua_string(keys)
                    );
                    format!("{row}.when")
                }
                _ => return Err("an unnamed condition cannot be exported"),
            }),
        ),
        other => (other, None),
    };
    let cmd = match inner {
        Binding::Command(call) => {
            let commands = &ed.reg.commands;
            let command = match commands.id(&call.name).and_then(|id| commands.get(id)) {
                Some(d) if d.flags.contains(ned_core::CmdFlags::ANONYMOUS) => {
                    return Err("an anonymous function cannot be exported");
                }
                // init.lua and packages can define these after the scheme loads.
                Some(d)
                    if matches!(d.handler, Handler::Sync(_) | Handler::Async(_) | Handler::Each(_))
                        && !d.flags.contains(ned_core::CmdFlags::PLACEHOLDER) =>
                {
                    handle(&call.name)
                }
                _ => lua_string(&call.name),
            };
            return call_expression(call, command, when);
        }
        Binding::Undefined => "\"undefined\"".to_owned(),
        Binding::Hide => "false".to_owned(),
        Binding::Prefix(map) => {
            if internal(ed, *map).is_some() {
                return Err("a conditional implicit prefix cannot be exported");
            }
            let name = ed.reg.keymaps.name_of(*map).ok_or("a prefix map that is gone")?;
            let condition = when.map_or_else(String::new, |w| format!(", when = {w}"));
            return Ok(format!("{{ keymap = {}{condition} }}", lua_string(name)));
        }
        Binding::When(..) => return Err("nested conditions cannot be exported"),
    };
    Ok(match when {
        Some(when) => format!("{{ cmd = {cmd}, when = {when} }}"),
        None => cmd,
    })
}

/// Use command handles so unknown names fail when the scheme loads.
fn handle(name: &str) -> String {
    let mut out = String::from("ned.cmd");
    for segment in name.split('.') {
        let field = field_name(segment);
        if !field.starts_with('[') {
            out.push('.');
        }
        out.push_str(&field);
    }
    out
}

/// Help uses quoted names and can narrow a condition to one key.
pub(crate) fn call_expression(
    call: &CommandCall,
    command: String,
    when: Option<String>,
) -> Result<String, &'static str> {
    let repeats = match call.repeat {
        None | Some(Repeat::Group(_)) => None,
        Some(Repeat::Off) => Some("repeats = false".to_owned()),
        Some(Repeat::Key { key, timeout }) => {
            let on = key.map_or_else(|| "true".to_owned(), |key| lua_string(&key.to_string()));
            Some(match timeout {
                Some(timeout) => format!("repeats = {on}, timeout = {}", timeout.as_secs_f64()),
                None => format!("repeats = {on}"),
            })
        }
    };
    if call.args.is_none() && call.prefix.is_none() && when.is_none() && repeats.is_none() {
        return Ok(command);
    }
    let mut fields = vec![format!("cmd = {command}")];
    if let Some(args) = &call.args {
        let values: Result<Vec<String>, _> = args.iter().map(value_lua).collect();
        fields.push(format!("args = {{ {} }}", values?.join(", ")));
    }
    match call.prefix {
        Some(PrefixScale::Times(n)) => fields.push(format!("prefix = {n}")),
        Some(PrefixScale::Universal) => fields.push("prefix = \"C-u\"".to_owned()),
        None => {}
    }
    if let Some(when) = when {
        fields.push(format!("when = {when}"));
    }
    fields.extend(repeats);
    Ok(format!("{{ {} }}", fields.join(", ")))
}

fn value_lua(value: &Value) -> Result<String, &'static str> {
    Ok(match value {
        Value::Nil => "nil".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Num(x) if x.is_finite() => format!("{x:?}"),
        Value::Str(s) => lua_string(s),
        Value::List(items) => {
            let items: Result<Vec<String>, _> = items.iter().map(value_lua).collect();
            format!("{{ {} }}", items?.join(", "))
        }
        Value::Map(fields) => {
            let fields: Result<Vec<String>, &'static str> = fields
                .iter()
                .map(|(k, v)| Ok(format!("{} = {}", field_name(k), value_lua(v)?)))
                .collect();
            format!("{{ {} }}", fields?.join(", "))
        }
        _ => return Err("an argument that is no plain value"),
    })
}

fn field_lua(value: &Value) -> Result<String, &'static str> {
    let entries: Vec<String> = match value {
        Value::List(items) => items.iter().map(value_lua).collect::<Result<_, _>>()?,
        Value::Map(fields) => fields
            .iter()
            .map(|(k, v)| Ok(format!("{} = {}", field_name(k), value_lua(v)?)))
            .collect::<Result<_, &'static str>>()?,
        _ => return value_lua(value),
    };
    if entries.is_empty() {
        return Ok("{}".to_owned());
    }
    Ok(format!("{{\n    {},\n  }}", entries.join(",\n    ")))
}

fn target(args: &Args, config: Option<PathBuf>) -> Result<(String, PathBuf), CmdError> {
    let name = match args.get(0) {
        Some(ArgValue::Text(text) | ArgValue::Value(Value::Str(text))) => text.trim().to_owned(),
        _ => String::new(),
    };
    if !is_scheme_name(&name) {
        return Err(CmdError::user(format!(
            "A key scheme is named with letters, digits, _ and -, not {name:?}"
        )));
    }
    let dir =
        config.ok_or_else(|| CmdError::user("This editor has no configuration directory to export into"))?;
    let path = dir.join(SCHEMES_DIR).join(format!("{name}.lua"));
    Ok((name, path))
}

/// Call outside `update` because this runs Lua.
pub(crate) fn scheme_fields(core: &AsyncCx) -> Result<SchemeFields, CmdError> {
    read_fields(core, r#"return require("ned.layouts").active_fields()"#)
}

fn read_fields(core: &AsyncCx, probe: &str) -> Result<SchemeFields, CmdError> {
    let mut fields = SchemeFields::default();
    if let Some(host) = core.read(|r| r.editor().reg.hooks.script_host.clone())? {
        let value = host.eval(core, EXPORT, probe).map_err(CmdError::from)?;
        match value {
            Value::Map(_) | Value::Nil => fields = SchemeFields::from_value(&value),
            Value::List(items) if items.is_empty() => {}
            _ => return Err(CmdError::user("The active key scheme returned invalid fields")),
        }
    }
    Ok(fields)
}

pub fn active_fields(core: &AsyncCx) -> Result<SchemeFields, CmdError> {
    let mut fields = read_fields(core, r#"return require("ned.layouts").active_fields(true)"#)?;
    fields.menus = menus(core)?;
    Ok(fields)
}

fn export(core: AsyncCx, _inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let fields = active_fields(&core)?;
        let (text, config) = core.read(|r| {
            let ed = r.editor();
            let scheme = ed
                .reg
                .options
                .id("keys.scheme")
                .map(|id| ned_core::option::store::value(ed, id, None, None))
                .and_then(|v| v.as_str().map(|s| format!("the key scheme {s}")))
                .unwrap_or_else(|| "the editor".to_owned());
            let config = ed.ext.get::<Dirs>().map(|d| d.config().to_path_buf());
            (render(ed, &scheme, &fields), config)
        })?;
        let (text, omitted) = text?;
        let (name, path) = target(&args, config)?;
        let vfs = core.services().vfs.clone();
        // A scheme is a file or a folder, never both: writing `NAME.lua` beside the folder `NAME/` would
        // leave neither loadable.
        let folder = path.with_extension("");
        if ned_platform::fs::if_present(vfs.stat(&folder).await)
            .map_err(|err| CmdError::user(format!("Cannot check {}: {err}", abbreviate(&folder))))?
            .is_some_and(|s| s.kind == ned_platform::fs::FileKind::Dir)
        {
            return Err(CmdError::user(format!(
                "Your key scheme {name} is the folder {}/: export under another name",
                abbreviate(&folder)
            )));
        }
        let bytes = Bytes::from(text.clone().into_bytes());
        let kept = save_keeping_backup(&core, &path, bytes).await?;
        core.update(|cx| {
            let written = vec![
                Value::Str(Arc::from(path.to_string_lossy().as_ref())),
                Value::Str(Arc::from(text)),
            ];
            cx.emit(EventKind::Custom(Arc::from(SCHEME_WRITTEN)), None, written);
            let mut wrote = abbreviate(&path).to_string();
            if let Kept::Backup(backup) = &kept {
                let _ = write!(wrote, " (the earlier file is {})", abbreviate(backup));
            }
            let mut message = format!("Wrote {wrote}: keys.scheme = \"{name}\" chooses it");
            if !omitted.is_empty() {
                let _ = write!(message, ". Omitted {}", omitted.join(", "));
            }
            cx.editor().message(message);
        })?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            EXPORT,
            "Write the keys in effect as a key scheme of yours, ~/.config/ned/keys/NAME.lua.",
            Handler::Async(export),
        )
        .with_args([ArgSpec::Text {
            prompt: Arc::from("Export the keys as the scheme: "),
            history: None,
            initial: Initial::Empty,
        }]),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_carry_their_arguments_scale_and_condition() {
        let call = CommandCall {
            name: Arc::from("edit.kill_word"),
            args: None,
            prefix: Some(PrefixScale::Times(-1)),
            repeat: None,
        };
        assert_eq!(
            call_expression(&call, handle(&call.name), None).as_deref(),
            Ok("{ cmd = ned.cmd.edit.kill_word, prefix = -1 }")
        );
        let pivot = CommandCall {
            name: Arc::from("prompt.pivot"),
            args: Some(Arc::from(vec![Value::Map(std::rc::Rc::new(
                [(Arc::from("cmd"), Value::Str(Arc::from("file.recent")))]
                    .into_iter()
                    .collect(),
            ))])),
            prefix: None,
            repeat: None,
        };
        assert_eq!(
            call_expression(&pivot, handle(&pivot.name), Some(lua_string("list.browsing"))).as_deref(),
            Ok(
                "{ cmd = ned.cmd.prompt.pivot, args = { { cmd = \"file.recent\" } }, when = \"list.browsing\" }"
            )
        );
    }
}
