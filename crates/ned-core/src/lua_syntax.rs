// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fmt::Write as _;

const RESERVED: [&str; 22] = [
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in", "local",
    "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

/// Use three digits per UTF-8 byte so Lua 5.4 and LuaJIT leave a following digit alone.
pub fn string_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => {
                for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                    let _ = write!(out, "\\{byte:03}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn is_identifier(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !RESERVED.contains(&name)
}

pub fn field_name(name: &str) -> String {
    if is_identifier(name) {
        name.to_owned()
    } else {
        format!("[{}]", string_literal(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_keep_the_digits_after_them() {
        assert_eq!(
            string_literal("\t1"),
            r#""\0091""#,
            "not \\91, which Lua reads as `[`"
        );
        assert_eq!(string_literal("\u{1}2"), r#""\0012""#);
        assert_eq!(
            string_literal("\u{85}x"),
            r#""\194\133x""#,
            "a C1 control is its UTF-8 bytes"
        );
        assert_eq!(string_literal("a\nb"), r#""a\nb""#);
    }
}
