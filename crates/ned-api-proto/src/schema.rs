// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compatibility checks for the generated ned-api schema. Old clients must still be able to
//! send every old alternative and understand every new one.

use std::collections::BTreeSet;

use schemars::generate::{SchemaGenerator, SchemaSettings};
use serde_json::{Map, Value, json};

use crate::PROTOCOL_VERSION;
use crate::events::{EVENT, EVENTS_LOST, EventParams, EventsLostParams};
use crate::methods::{Method, Visit, catalogue};

pub fn document() -> Value {
    let mut generator = SchemaSettings::draft2020_12().into_generator();
    let mut methods = Methods {
        generator: &mut generator,
        entries: Map::new(),
    };
    catalogue(&mut methods);
    let methods = methods.entries;
    let notifications = json!({
        EVENT: {
            "doc": "An event of a subscription.",
            "params": generator.subschema_for::<EventParams>(),
        },
        EVENTS_LOST: {
            "doc": "The subscription fell behind the ring and ended.",
            "params": generator.subschema_for::<EventsLostParams>(),
        },
    });
    let events = crate::events::schemas(&mut generator);
    let defs = generator.take_definitions(true);
    let mut document = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "ned-api",
        "protocol_version": PROTOCOL_VERSION,
        "methods": methods,
        "notifications": notifications,
        "events": events,
        "error_kinds": crate::errors::kinds().collect::<Vec<_>>(),
        "$defs": defs,
    });
    // Keys sorted by name at every level, so the text and the `api.schema` reply do not depend on
    // serde_json's `preserve_order` feature, which another crate of the build may switch on.
    document.sort_all_objects();
    document
}

pub fn text() -> String {
    let mut text = serde_json::to_string_pretty(&document()).unwrap_or_default();
    text.push('\n');
    text
}

struct Methods<'g> {
    generator: &'g mut SchemaGenerator,
    entries: Map<String, Value>,
}

impl Visit for Methods<'_> {
    fn method<M: Method>(&mut self) {
        let params = self.generator.subschema_for::<M::Params>();
        let result = self.generator.subschema_for::<M::Result>();
        self.entries.insert(
            M::NAME.to_owned(),
            json!({ "doc": M::DOC, "params": params, "result": result }),
        );
    }
}

pub fn breaking_changes(old: &Value, new: &Value) -> Vec<String> {
    let mut problems = Vec::new();
    for section in ["methods", "notifications", "events"] {
        for name in keys(&old[section]) {
            let Some(after) = new[section].get(&name) else {
                problems.push(format!("{section}: `{name}` was removed"));
                continue;
            };
            for field in ["params", "result"] {
                if shape(&old[section][&name][field]) != shape(&after[field]) {
                    problems.push(format!("{section}: `{name}` changed its {field} type"));
                }
            }
        }
    }
    for kind in strings(&old["error_kinds"]).difference(&strings(&new["error_kinds"])) {
        problems.push(format!("error kind `{kind}` was removed"));
    }
    let sent = reached(old, &[("methods", "params")]);
    let received = reached(
        old,
        &[
            ("methods", "result"),
            ("notifications", "params"),
            ("events", "params"),
        ],
    );
    let (old_defs, new_defs) = (&old["$defs"], &new["$defs"]);
    for name in keys(old_defs) {
        let Some(after) = new_defs.get(&name) else {
            problems.push(format!("type `{name}` was removed"));
            continue;
        };
        let role = Role {
            sent: sent.contains(&name),
            received: received.contains(&name),
        };
        compare_type(&name, &old_defs[&name], after, role, &mut problems);
    }
    problems
}

/// Direction is relative to the client. A type can travel both ways.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Role {
    sent: bool,
    received: bool,
}

fn check_alternatives(
    name: &str,
    sender: &Value,
    receiver: &Value,
    change: &str,
    problems: &mut Vec<String>,
) {
    for kind in ["anyOf", "oneOf"] {
        if let Some(variants) = sender[kind].as_array() {
            let accepted: Vec<_> = receiver[kind]
                .as_array()
                .into_iter()
                .flatten()
                .map(shape)
                .collect();
            for (index, variant) in variants.iter().enumerate() {
                if !accepted.contains(&shape(variant)) {
                    problems.push(format!(
                        "`{name}` {kind} alternative {index} was {change} or changed"
                    ));
                }
            }
        }
    }
}

/// Parameters cannot require more fields. Results and events cannot guarantee fewer.
fn compare_type(name: &str, old: &Value, new: &Value, role: Role, problems: &mut Vec<String>) {
    if is_union(old) != is_union(new) || own_shape(old) != own_shape(new) {
        problems.push(format!("`{name}` changed its type"));
    }
    let (before, after) = (&old["properties"], &new["properties"]);
    for field in keys(before) {
        match after.get(&field) {
            None => problems.push(format!("`{name}.{field}` was removed")),
            Some(now) if shape(now) != shape(&before[&field]) => {
                problems.push(format!("`{name}.{field}` changed its type"));
            }
            Some(_) => {}
        }
    }
    let (was, is) = (strings(&old["required"]), strings(&new["required"]));
    if role.sent {
        check_alternatives(name, old, new, "removed", problems);
        for field in is.difference(&was) {
            problems.push(format!("`{name}.{field}` is newly required"));
        }
    }
    if role.received {
        check_alternatives(name, new, old, "added", problems);
        for field in was.difference(&is) {
            problems.push(format!("`{name}.{field}` is no longer always present"));
        }
    }
}

fn is_union(schema: &Value) -> bool {
    schema.get("anyOf").is_some() || schema.get("oneOf").is_some()
}

/// Exclude the parts checked separately by `compare_type`.
fn own_shape(schema: &Value) -> Value {
    let mut own = shape(schema);
    if let Some(map) = own.as_object_mut() {
        for key in ["properties", "required", "anyOf", "oneOf", "enum"] {
            map.remove(key);
        }
    }
    own
}

fn strings(array: &Value) -> BTreeSet<String> {
    array
        .as_array()
        .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

fn shape(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| !matches!(k.as_str(), "description" | "default" | "title" | "examples"))
                .map(|(k, v)| (k.clone(), shape(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(shape).collect()),
        other => other.clone(),
    }
}

/// Follow `$ref` transitively so nested types inherit the direction of their use.
fn reached(doc: &Value, entries: &[(&str, &str)]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut pending: Vec<String> = Vec::new();
    for (section, key) in entries {
        for entry in doc[*section].as_object().into_iter().flat_map(|e| e.values()) {
            references(&entry[*key], &mut pending);
        }
    }
    while let Some(name) = pending.pop() {
        if found.insert(name.clone()) {
            references(&doc["$defs"][&name], &mut pending);
        }
    }
    found
}

fn references(schema: &Value, out: &mut Vec<String>) {
    match schema {
        Value::Object(map) => {
            for (key, value) in map {
                match (key.as_str(), value.as_str()) {
                    ("$ref", Some(reference)) => {
                        if let Some(name) = reference.strip_prefix("#/$defs/") {
                            out.push(name.to_owned());
                        }
                    }
                    _ => references(value, out),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| references(item, out)),
        _ => {}
    }
}

fn keys(value: &Value) -> BTreeSet<String> {
    value
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additions_are_not_breaking_and_removals_are() {
        let old = document();
        assert!(breaking_changes(&old, &old).is_empty());
        let mut new = old.clone();
        new["methods"]["x.new"] = json!({ "doc": "new", "params": {}, "result": {} });
        new["$defs"]["BufferReadParams"]["properties"]["extra"] = json!({ "type": "string" });
        assert!(
            breaking_changes(&old, &new).is_empty(),
            "{:?}",
            breaking_changes(&old, &new)
        );
        let mut removed = old.clone();
        removed["methods"].as_object_mut().unwrap().remove("ping");
        removed["$defs"]["BufferReadParams"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        removed["$defs"]["BufferReadParams"]["required"] = json!(["start_line"]);
        let problems = breaking_changes(&old, &removed);
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[test]
    fn changing_a_catalogue_reference_breaks_even_when_both_definitions_survive() {
        let old = document();
        for (section, name, field) in [
            ("methods", "buffer.read", "params"),
            ("methods", "buffer.read", "result"),
            ("notifications", EVENT, "params"),
            ("events", "buffer.opened", "params"),
        ] {
            let mut new = old.clone();
            new[section][name][field]["description"] = json!("annotation");
            assert!(breaking_changes(&old, &new).is_empty());
            new[section][name][field]["$ref"] = json!("#/$defs/Empty");
            let changes = breaking_changes(&old, &new);
            assert_eq!(changes.len(), 1);
            assert!(changes[0].contains(name));
        }
    }

    #[test]
    fn changes_to_unions_error_kinds_and_nested_types_break_compatibility() {
        let old = document();
        let mut fewer = old.clone();
        for (name, kind) in [("AgentSessionRef", "anyOf"), ("ExtensionCallKind", "oneOf")] {
            fewer["$defs"][name][kind].as_array_mut().unwrap().remove(0);
        }
        let mut plain = old.clone();
        plain["$defs"]["ExtensionCallKind"] = json!({"type": "string"});

        let errors = json!({"error_kinds": ["busy", "cancelled"]});
        let renamed = json!({"error_kinds": ["cancelled", "occupied"]});

        // BufferEditParams.edits contains TextEdit.
        let mut nested = old.clone();
        nested["$defs"]["TextEdit"]["required"] = json!(["range", "text", "extra"]);
        nested["$defs"]["TextEdit"]["properties"]["extra"] = json!({ "type": "string" });
        let mut optional = old.clone();
        optional["$defs"]["BufferReadResult"]["required"] =
            json!(["buffer", "revision", "modified", "line_count"]);

        for (before, after, field) in [
            (&old, &fewer, "AgentSessionRef"),
            (&fewer, &old, "ExtensionCallKind"),
            (&old, &plain, "ExtensionCallKind"),
            (&errors, &renamed, "busy"),
            (&old, &nested, "TextEdit.extra"),
            (&old, &optional, "BufferReadResult.text"),
        ] {
            let changes = breaking_changes(before, after);
            assert_eq!(changes.len(), 1, "{changes:?}");
            assert!(changes[0].contains(field), "{changes:?}");
        }
    }
}
