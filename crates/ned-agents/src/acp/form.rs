// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2027 Vostranox

//! Decode a whole ACP form before asking the first question. A choice's label is for
//! display only. The answer must carry the original string or JSON boolean.

use serde_json::Value;

const MAX_FIELDS: usize = 32;
const MAX_CHOICES: usize = 64;
const INVALID: &str = "Invalid agent question";
const UNSUPPORTED: &str = "Unsupported agent question";

type Parsed<T> = Result<T, &'static str>;

pub(super) struct Form {
    pub message: String,
    pub fields: Vec<Field>,
    pub asynchronous: bool,
}

pub(super) struct Field {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    /// An empty list denotes a free text answer.
    pub choices: Vec<Choice>,
    pub required: bool,
    pub note_for: Option<String>,
}

pub(super) struct Choice {
    pub label: String,
    pub description: Option<String>,
    pub value: Value,
}

pub(super) fn parse(request: &Value) -> Parsed<Form> {
    let schema = &request["requestedSchema"];
    if request["mode"] != "form" || schema["type"] != "object" {
        return Err(UNSUPPORTED);
    }
    check_secret(request)?;
    check_keys(
        schema,
        &[
            "$schema",
            "type",
            "title",
            "description",
            "properties",
            "required",
            "additionalProperties",
            "_meta",
        ],
    )?;
    if schema
        .get("additionalProperties")
        .is_some_and(|v| !v.is_boolean())
    {
        return Err(UNSUPPORTED);
    }
    let message = text(&request["message"])?;
    let properties = schema["properties"].as_object().ok_or(INVALID)?;
    if !(1..=MAX_FIELDS).contains(&properties.len()) {
        return Err(UNSUPPORTED);
    }
    let mut fields = Vec::<Field>::new();
    if let Some(required) = schema.get("required") {
        let required = required.as_array().ok_or(INVALID)?;
        if required.len() > properties.len() {
            return Err(INVALID);
        }
        for name in required {
            let id = name.as_str().ok_or(INVALID)?;
            if fields.iter().any(|f| f.id == id) {
                return Err(INVALID);
            }
            fields.push(field(id, properties.get(id).ok_or(INVALID)?, true)?);
        }
    }
    let mut notes = Vec::new();
    for (id, spec) in properties {
        if fields.iter().any(|f| &f.id == id) {
            continue;
        }
        let field = field(id, spec, false)?;
        if field.note_for.is_some() {
            notes.push(field);
        } else {
            fields.push(field);
        }
    }
    // Codex gives a note its own field id, which can differ from "<question>_note".
    // Keep it next to its question even when the JSON object was sorted by key.
    for note in notes {
        let target = fields
            .iter()
            .position(|f| Some(&f.id) == note.note_for.as_ref() && !f.choices.is_empty())
            .ok_or(INVALID)?;
        if fields.get(target + 1).is_some_and(|f| f.note_for.is_some()) {
            return Err(INVALID);
        }
        fields.insert(target + 1, note);
    }
    Ok(Form {
        message,
        fields,
        asynchronous: ned_acp::client::async_question(request),
    })
}

// Don't silently treat a constrained or protected input as ordinary text.
fn check_keys(spec: &Value, allowed: &[&str]) -> Parsed<()> {
    if spec
        .as_object()
        .ok_or(INVALID)?
        .keys()
        .any(|k| !allowed.contains(&k.as_str()))
    {
        return Err(UNSUPPORTED);
    }
    check_secret(spec)
}

// Replies are visible in the conversation. A privacy flag can cover the whole
// form or just one of its fields.
fn check_secret(spec: &Value) -> Parsed<()> {
    for secret in [&spec["_meta"]["isSecret"], &spec["_meta"]["codex"]["isSecret"]] {
        if !secret.is_null() && secret.as_bool() != Some(false) {
            return Err("Secret answers are not supported");
        }
    }
    Ok(())
}

fn text(value: &Value) -> Parsed<String> {
    let s = value.as_str().ok_or(INVALID)?;
    if s.len() > 4096 || s.trim().is_empty() {
        return Err(INVALID);
    }
    Ok(s.to_owned())
}

fn description(value: &Value) -> Parsed<Option<String>> {
    match &value["description"] {
        Value::Null => Ok(None),
        Value::String(s) if s.is_empty() => Ok(None),
        v => text(v).map(Some),
    }
}

fn field(id: &str, spec: &Value, required: bool) -> Parsed<Field> {
    if id.len() > 256 || id.trim().is_empty() || id.chars().any(char::is_control) {
        return Err(INVALID);
    }
    check_keys(
        spec,
        &[
            "type",
            "title",
            "description",
            "_meta",
            "default",
            "oneOf",
            "enum",
            "enumNames",
        ],
    )?;
    let meta = &spec["_meta"]["codex"];
    let choices = choices(spec)?;
    let note_for = if meta["role"] == "user_note" {
        if required || !choices.is_empty() {
            return Err(INVALID);
        }
        Some(text(&meta["questionId"])?)
    } else {
        None
    };
    Ok(Field {
        id: id.to_owned(),
        title: if spec["title"].is_null() {
            id.to_owned()
        } else {
            text(&spec["title"])?
        },
        description: description(spec)?,
        choices,
        required,
        note_for,
    })
}

fn choices(spec: &Value) -> Parsed<Vec<Choice>> {
    let named = spec.get("oneOf").is_some();
    let enumerated = spec.get("enum").is_some() || spec.get("enumNames").is_some();
    if !named && !enumerated {
        return match spec["type"].as_str() {
            Some("string") => Ok(Vec::new()),
            Some("boolean") => Ok([("Yes", true), ("No", false)]
                .map(|(label, value)| Choice {
                    label: label.to_owned(),
                    description: None,
                    value: Value::Bool(value),
                })
                .into()),
            _ => Err(UNSUPPORTED),
        };
    }
    if spec["type"] != "string" || named && enumerated {
        return Err(UNSUPPORTED);
    }
    let values = spec[if named { "oneOf" } else { "enum" }]
        .as_array()
        .ok_or(INVALID)?;
    if !(1..=MAX_CHOICES).contains(&values.len()) {
        return Err(UNSUPPORTED);
    }
    let labels = match spec.get("enumNames") {
        None => values,
        Some(Value::Array(labels)) if labels.len() == values.len() => labels,
        _ => return Err(INVALID),
    };
    let mut choices = Vec::new();
    for (option, label) in values.iter().zip(labels) {
        let (value, label, description) = if named {
            check_keys(option, &["const", "title", "description", "_meta"])?;
            (
                text(&option["const"])?,
                text(&option["title"])?,
                description(option)?,
            )
        } else {
            (text(option)?, text(label)?, None)
        };
        if choices
            .iter()
            .any(|c: &Choice| c.label == label || c.value == value)
        {
            return Err(INVALID);
        }
        choices.push(Choice {
            label,
            description,
            value: Value::String(value),
        });
    }
    Ok(choices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(properties: Value) -> Value {
        json!({
            "mode": "form", "message": "Choose an approach",
            "requestedSchema": {"type": "object", "properties": properties}
        })
    }

    #[test]
    fn codex_notes_follow_their_question_even_when_the_keys_are_sorted() {
        let mut r = request(json!({
            "comment": {"type": "string", "_meta": {"codex": {
                "role": "user_note", "questionId": "plan", "isSecret": false
            }}},
            "details": {"type": "string"},
            "plan": {
                "type": "string", "title": "Which plan?", "description": "Strategy",
                "_meta": {"codex": {"isOther": true, "isSecret": false}},
                "oneOf": [
                    {"const": "A", "title": "Plan A", "description": "First choice"},
                    {"const": "None of the above", "title": "None of the above"}
                ]
            }
        }));
        r["requestedSchema"]["required"] = json!(["plan", "details"]);
        let form = parse(&r).unwrap();
        assert!(!form.asynchronous);
        assert_eq!(form.message, "Choose an approach");
        let [plan, note, details] = form.fields.as_slice() else {
            panic!()
        };
        assert_eq!(plan.title, "Which plan?");
        assert_eq!(plan.description.as_deref(), Some("Strategy"));
        assert!(plan.required && details.required && !note.required);
        assert_eq!(plan.choices[0].label, "Plan A");
        assert_eq!(plan.choices[0].description.as_deref(), Some("First choice"));
        assert_eq!(plan.choices[0].value, "A");
        assert_eq!(note.id, "comment");
        assert_eq!(note.note_for.as_ref(), Some(&plan.id));
        assert!(note.choices.is_empty() && details.choices.is_empty());
        r["requestedSchema"].as_object_mut().unwrap().remove("required");
        r["_meta"] = json!({"codex": {"delivery": "async"}});
        let form = parse(&r).unwrap();
        assert!(form.asynchronous && form.fields.iter().all(|f| !f.required));
        assert_eq!(form.fields.last().unwrap().id, "comment");
    }

    #[test]
    fn answers_keep_the_wire_value_and_type() {
        let r = request(json!({
            "a": {"type": "boolean"},
            "b": {"type": "string", "enum": ["v1", "v2"], "enumNames": ["First", "Second"]},
            "c": {"type": "string", "enum": ["plain"]}
        }));
        let form = parse(&r).unwrap();
        let [a, b, c] = form.fields.as_slice() else {
            panic!()
        };
        assert_eq!(a.choices[0].value, Value::Bool(true));
        assert_eq!(a.choices[1].value, Value::Bool(false));
        assert_eq!(b.choices[1].label, "Second");
        assert_eq!(b.choices[1].value, "v2");
        assert_eq!(c.choices[0].label, "plain");
    }

    #[test]
    fn a_secret_marker_on_the_request_or_schema_covers_every_field() {
        for meta in [json!({"isSecret": true}), json!({"codex": {"isSecret": true}})] {
            let mut r = request(json!({"answer": {"type":"string"}}));
            r["_meta"] = meta.clone();
            assert!(parse(&r).is_err());
            r["_meta"] = Value::Null;
            r["requestedSchema"]["_meta"] = meta;
            assert!(parse(&r).is_err());
        }
    }

    #[test]
    fn one_invalid_or_secret_field_rejects_the_whole_form() {
        for spec in [
            json!({"type": "string", "_meta": {"codex": {"isSecret": true}}}),
            json!({"type": "string", "_meta": {"codex": {"role": "user_note", "questionId": "missing"}}}),
            json!({"type": "string", "format": "password"}),
            json!({"type": "integer"}),
            json!({"type": "string", "oneOf": [{"const": 3, "title": "Three"}]}),
            json!({"type": "string", "enum": ["a", "b"], "enumNames": ["A"]}),
            json!({"type": "string", "oneOf": null}),
            json!({"type": "string", "enum": []}),
            json!({"type": "string", "enum": (0..=MAX_CHOICES).map(|i| i.to_string()).collect::<Vec<_>>()}),
        ] {
            assert!(parse(&request(json!({"valid": {"type": "string"}, "other": spec}))).is_err());
        }
        let mut r = request(json!({"a": {"type":"string"}, "b": {"type":"string"}}));
        for required in [json!(["missing"]), json!(["a", "a"])] {
            r["requestedSchema"]["required"] = required;
            assert!(parse(&r).is_err());
        }
        let mut fields = json!({});
        for i in 0..=MAX_FIELDS {
            fields[i.to_string()] = json!({"type": "string"});
        }
        assert!(parse(&request(fields)).is_err());
    }
}
