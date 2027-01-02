// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Option values and configuration examples for help pages.

use ned_core::lua_syntax::{is_identifier, string_literal as lua_string};
use ned_core::option::literal::{lua_value, toml_key, toml_value};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use ned_core::option::def::OptionDef;
use ned_core::option::{AUTO, OptFlags, OptType, ScopeMask};
use ned_core::value::Value;

/// Omitting a TOML key gives `nil` only when `nil` is the default.
pub(crate) fn values(ty: &OptType, default: &Value) -> Vec<String> {
    match ty {
        OptType::Optional(inner) if *default != Value::Nil => {
            vec![format!(
                "Values: {}, or nil (settings.toml cannot hold it)",
                shape(inner)
            )]
        }
        OptType::Record(fields) => {
            std::iter::once("Values: a table with these fields, each optional:".to_owned())
                .chain(fields.iter().map(|(name, ty)| format!("  {name}: {}", shape(ty))))
                .collect()
        }
        ty => vec![format!("Values: {}", shape(ty))],
    }
}

fn shape(ty: &OptType) -> String {
    match ty {
        OptType::Bool => "true or false".to_owned(),
        OptType::Enum(names) => {
            let names: Vec<String> = names.iter().map(|name| lua_string(name)).collect();
            format!("one of {}", names.join(", "))
        }
        OptType::Either(a, b) => format!("{} or {}", shape(a), shape(b)),
        OptType::List(item) => format!(
            "a list ({{ … }} in Lua, [ … ] in TOML). Each item is {}",
            shape(item)
        ),
        OptType::Map(item) => format!("a table {{ name = … }}. Each value is {}", shape(item)),
        OptType::Optional(inner) => format!("{}, or nil (in settings.toml: no key)", shape(inner)),
        OptType::Auto(inner) => format!("{}, or {}", lua_string(AUTO), shape(inner)),
        OptType::OrFalse(inner) => format!("{}, or false for none", shape(inner)),
        ty => ty.describe(),
    }
}

const LOCAL_SCOPES: [(ScopeMask, &str, &str); 4] = [
    (ScopeMask::MODE, "For one major mode:", "mode = \"rust\""),
    (
        ScopeMask::BUFFER,
        "For one buffer:",
        "buffer = ned.buffer.current()",
    ),
    (ScopeMask::VIEW, "For one window:", "view = ned.view.current()"),
    (
        ScopeMask::FRAME,
        "For one frame (an OS window; `ned -c --set` for a new one):",
        "frame = ned.frame.current()",
    ),
];

const PROJECT_SCOPE: &str = "project = \"/path/to/project\"";

fn scoped_assignment(name: &str, lua: &str, scope: &str) -> String {
    format!("ned.option.set({}, {lua}, {{ {scope} }})", lua_string(name))
}

/// In `settings.toml` the table supplies the first part of a dotted option name.
fn toml_assignment(name: &str, value: &str) -> String {
    let key = name.split_once('.').map_or(name, |(_, key)| key);
    format!("{} = {value}", toml_key(key))
}

pub(crate) fn lua_setting(def: &OptionDef, value: &Value) -> Option<String> {
    let lua = lua_value(value);
    if def.scopes.contains(ScopeMask::GLOBAL) {
        return Some(lua_assignment(&def.name, &lua));
    }
    let scope = LOCAL_SCOPES
        .into_iter()
        .find(|(scope, ..)| def.scopes.contains(*scope))
        .map(|(_, _, scope)| scope)
        .or_else(|| def.scopes.contains(ScopeMask::PROJECT).then_some(PROJECT_SCOPE))?;
    Some(scoped_assignment(&def.name, &lua, scope))
}

pub(crate) fn toml_setting(name: &str, value: &Value) -> Option<String> {
    toml_value(value).map(|v| toml_assignment(name, &v))
}

/// `describe::setting_lines` splits the examples by heading and indentation.
pub(crate) fn setting(def: &OptionDef, example: &Value) -> Vec<String> {
    let name = &*def.name;
    let lua = lua_value(example);
    let toml = toml_value(example);
    let mut lines = Vec::new();
    if def.scopes.contains(ScopeMask::GLOBAL) {
        lines.push("Set it in init.lua:".to_owned());
        lines.push(format!("  {}", lua_assignment(name, &lua)));
        if let Some(toml) = &toml {
            let table = name
                .split_once('.')
                .map_or_else(String::new, |(group, _)| format!(", under [{}]", toml_key(group)));
            lines.push(format!("or in settings.toml{table}:"));
            lines.push(format!("  {}", toml_assignment(name, toml)));
        }
    }
    let set = |scope: &str| format!("  {}", scoped_assignment(name, &lua, scope));
    if def.scopes.contains(ScopeMask::PROJECT) {
        lines.push("For one project (or under [options] in its .ned/project.toml):".to_owned());
        lines.push(set(PROJECT_SCOPE));
        if let Some(toml) = &toml {
            let trust = if def.flags.contains(OptFlags::SAFE) {
                ""
            } else {
                "  # (applies once you trust the project)"
            };
            lines.push(format!("  {} = {toml}{trust}", toml_key(name)));
        }
    }
    for (scope, heading, lua_scope) in LOCAL_SCOPES {
        if def.scopes.contains(scope) {
            lines.push(heading.to_owned());
            lines.push(set(lua_scope));
        }
    }
    lines
}

pub(crate) fn example_value(def: &OptionDef, declared: Option<&Value>, default: &Value) -> Value {
    declared.cloned().unwrap_or_else(|| sample(&def.ty, default))
}

fn sample(ty: &OptType, default: &Value) -> Value {
    match (ty, default) {
        (OptType::Bool, Value::Bool(b)) => Value::Bool(!b),
        (OptType::Enum(names), default) => names
            .iter()
            .find(|name| default.as_str() != Some(&***name))
            .or_else(|| names.first())
            .map_or(Value::Nil, |name| Value::Str(Arc::clone(name))),
        (OptType::Optional(inner) | OptType::OrFalse(inner), default) => sample(inner, default),
        // `auto` alone wouldn't show how to set an explicit value.
        (OptType::Auto(inner), Value::Str(word)) if &**word == AUTO => made(inner),
        (_, default) if says_something(default) => default.clone(),
        (ty, _) => made(ty),
    }
}

fn says_something(v: &Value) -> bool {
    match v {
        Value::Nil => false,
        Value::Str(s) => !s.is_empty(),
        Value::List(items) => !items.is_empty(),
        Value::Map(map) => !map.is_empty(),
        _ => true,
    }
}

fn made(ty: &OptType) -> Value {
    let text = |s: &str| Value::Str(Arc::from(s));
    match ty {
        OptType::Either(a, _) => made(a),
        OptType::Bool => Value::Bool(true),
        OptType::Int { min, max } => Value::Int(1.clamp(*min, *max)),
        OptType::Number { min, max } => Value::Num(1.0_f64.clamp(*min, *max)),
        OptType::Str => text("…"),
        OptType::FrameSize => text("1200x800"),
        OptType::Enum(names) => names
            .first()
            .map_or(Value::Nil, |name| Value::Str(Arc::clone(name))),
        OptType::List(item) => Value::List(Rc::from([made(item)])),
        OptType::Map(item) => Value::Map(Rc::new(BTreeMap::from([(Arc::from("name"), made(item))]))),
        OptType::Record(fields) => Value::Map(Rc::new(
            fields
                .first()
                .map(|(name, ty)| (Arc::clone(name), made(ty)))
                .into_iter()
                .collect(),
        )),
        OptType::Optional(inner) | OptType::Auto(inner) | OptType::OrFalse(inner) => made(inner),
        OptType::Regex => text("^#"),
        OptType::Path => text("~/notes"),
        OptType::Color => text("#268bd2"),
        OptType::FontFamily => text("Iosevka"),
        OptType::Key => text("C-c a"),
        OptType::Command => text("file.find"),
        OptType::Mode => text("rust"),
        OptType::Face => text("region"),
    }
}

fn lua_assignment(name: &str, lua: &str) -> String {
    if name.split('.').all(is_identifier) {
        format!("ned.opt.{name} = {lua}")
    } else {
        format!("ned.option.set({}, {lua})", lua_string(name))
    }
}
