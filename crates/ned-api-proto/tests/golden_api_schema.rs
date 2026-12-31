// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::path::PathBuf;
use std::{fs, io};

use ned_api_proto::methods::{Method, Visit, catalogue};
use ned_api_proto::schema;
use serde_json::Value;

fn golden(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

fn baseline(read: io::Result<String>) -> io::Result<Option<(String, Value)>> {
    match read {
        Ok(text) => {
            let schema = serde_json::from_str(&text)?;
            Ok(Some((text, schema)))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[test]
fn the_schema_is_the_blessed_one_and_grows_only_additively() {
    let path = golden("ned-api.schema.json");
    let blessed = baseline(fs::read_to_string(&path))
        .unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()));
    if let Some((_, old)) = &blessed {
        let breaking = schema::breaking_changes(old, &schema::document());
        assert!(
            breaking.is_empty(),
            "the schema changed incompatibly: {breaking:#?}"
        );
    }
    let current = schema::text();
    if std::env::var_os("NED_BLESS").is_some() {
        fs::write(&path, &current).expect("the golden is written");
        return;
    }
    assert!(
        blessed.is_some_and(|(text, _)| text == current),
        "the schema differs from {}; bless an additive change with NED_BLESS=1",
        path.display()
    );
}

struct RoundTrip<'a> {
    method: &'a str,
    params: &'a Value,
    result: &'a Value,
    checked: Option<Result<(), String>>,
}

impl Visit for RoundTrip<'_> {
    fn method<M: Method>(&mut self) {
        if M::NAME != self.method {
            return;
        }
        self.checked = Some(
            round_trip::<M::Params>(M::NAME, "params", self.params)
                .and_then(|()| round_trip::<M::Result>(M::NAME, "result", self.result)),
        );
    }
}

fn round_trip<T>(method: &str, part: &str, value: &Value) -> Result<(), String>
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    let typed: T = serde_json::from_value(value.clone()).map_err(|err| format!("{method} {part}: {err}"))?;
    let encoded = serde_json::to_value(typed).map_err(|err| err.to_string())?;
    (encoded == *value)
        .then_some(())
        .ok_or_else(|| format!("{method} {part} came back as {encoded}"))
}

#[test]
fn the_wire_examples_decode_and_encode_back() {
    let text = fs::read_to_string(golden("exchanges.jsonl")).expect("the examples");
    let mut seen = std::collections::BTreeSet::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let example: Value = serde_json::from_str(line).expect("an example is JSON");
        let method = example["method"].as_str().expect("an example names its method");
        let mut check = RoundTrip {
            method,
            params: &example["params"],
            result: &example["result"],
            checked: None,
        };
        catalogue(&mut check);
        let checked = check
            .checked
            .unwrap_or_else(|| Err(format!("no method {method}")));
        assert_eq!(checked, Ok(()), "{line}");
        seen.insert(method.to_owned());
    }
    for method in [
        "initialize",
        "ping",
        "buffer.read",
        "buffer.edit",
        "buffer.list",
        "editor.wait",
        "askpass.read",
        "command.run",
        "events.subscribe",
        "selection.get",
        "diagnostics.get",
        "locations.show",
        "notify.show",
        "file.open",
        "frame.new",
        "lua.eval",
        "prompt.ask",
        "agent.prompt",
        "agent.get",
        "review.propose",
        "checkpoint.diff",
    ] {
        assert!(seen.contains(method), "no example of {method}");
    }
}
