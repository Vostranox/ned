// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fmt::Write as _;

use crate::lua_syntax::{field_name, string_literal};
use crate::value::Value;

/// `v` as Lua source, with `…` in place of handles and script values.
pub fn lua_value(v: &Value) -> String {
    match v {
        Value::Nil => "nil".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Num(n) => n.to_string(),
        Value::Str(s) => string_literal(s),
        Value::List(items) if items.is_empty() => "{}".to_owned(),
        Value::List(items) => {
            let items: Vec<String> = items.iter().map(lua_value).collect();
            format!("{{ {} }}", items.join(", "))
        }
        Value::Map(map) if map.is_empty() => "{}".to_owned(),
        Value::Map(map) => {
            let fields: Vec<String> = map
                .iter()
                .map(|(key, v)| format!("{} = {}", field_name(key), lua_value(v)))
                .collect();
            format!("{{ {} }}", fields.join(", "))
        }
        Value::Handle(_) | Value::Script(_) => "…".to_owned(),
    }
}

pub fn parse_toml(text: &str) -> Option<Value> {
    let parsed = toml::de::ValueDeserializer::parse(text).ok()?;
    let json: serde_json::Value = serde::Deserialize::deserialize(parsed).ok()?;
    Some(crate::session::recipe::value_from_json(&json))
}

/// `v` as a TOML value, or `None` if it contains `nil`, a handle or a script value.
pub fn toml_value(v: &Value) -> Option<String> {
    Some(match v {
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Num(n) if n.fract() == 0.0 && n.is_finite() => format!("{n:.1}"),
        Value::Num(n) => n.to_string(),
        Value::Str(s) => toml_string(s),
        Value::List(items) => {
            let items: Option<Vec<String>> = items.iter().map(toml_value).collect();
            format!("[{}]", items?.join(", "))
        }
        Value::Map(map) if map.is_empty() => "{}".to_owned(),
        Value::Map(map) => {
            let fields: Option<Vec<String>> = map
                .iter()
                .map(|(key, v)| Some(format!("{} = {}", toml_key(key), toml_value(v)?)))
                .collect();
            format!("{{ {} }}", fields?.join(", "))
        }
        Value::Nil | Value::Handle(_) | Value::Script(_) => return None,
    })
}

pub fn toml_key(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if bare { key.to_owned() } else { toml_string(key) }
}

pub fn toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
