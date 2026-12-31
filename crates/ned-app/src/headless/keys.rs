// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_display::{KeyInput, KeyParseError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Typed {
    Key(KeyInput),
    Text(String),
}

pub fn presses(spec: &str) -> Result<Vec<KeyInput>, KeyParseError> {
    KeyInput::try_spec(spec)
}

/// Characters without a US key arrive as input-method text.
pub fn typing(text: &str) -> Vec<Typed> {
    text.chars()
        .map(|c| {
            let name = match c {
                ' ' => "SPC".to_owned(),
                '\n' => "RET".to_owned(),
                '\t' => "TAB".to_owned(),
                c => c.to_string(),
            };
            match KeyInput::try_spec(&name).ok().and_then(|mut keys| keys.pop()) {
                Some(key) => Typed::Key(key),
                None => Typed::Text(c.to_string()),
            }
        })
        .collect()
}
