// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Printable chords never shift-translate (`K` stays `K`).

use ned_display::KeyOrText;

pub const SELF_INSERT: &str = "edit.self_insert";

pub fn printable_text(input: &KeyOrText) -> Option<Box<str>> {
    match input {
        KeyOrText::Text(text) if !text.is_empty() && !text.chars().any(char::is_control) => {
            Some(text.clone())
        }
        KeyOrText::Text(_) => None,
        KeyOrText::Chord(key) => match key.code() {
            ned_display::KeyCode::Char(c) if key.is_printable() => Some(c.to_string().into_boxed_str()),
            _ => None,
        },
    }
}
