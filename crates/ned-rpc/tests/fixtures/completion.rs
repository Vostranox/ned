// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The completion item shared by `ned-rpc`'s peer decode bench and `ned-lsp`'s request
//! decode bench, so both measure the same reply.

use serde_json::{Value, json};

pub fn item(i: usize) -> Value {
    json!({
        "label": format!("candidate_{i}"),
        "kind": 3,
        "detail": "fn(&mut self, s: &str) -> Result<(), Error>",
        "documentation": {"kind": "markdown", "value": "Inserts text at point.\n\n```rust\nbuf.insert(\"x\")\n```"},
        "sortText": format!("{i:08}"),
        "textEdit": {
            "range": {"start": {"line": 10, "character": 4}, "end": {"line": 10, "character": 7}},
            "newText": format!("candidate_{i}"),
        },
    })
}
