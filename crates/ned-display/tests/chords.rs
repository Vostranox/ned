// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Key normalization against winit events captured on Hyprland and in `win-fkr*`.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::path::{Path, PathBuf};

use ned_display::{KeyInput, KeyOrText, KeyboardOpts, Location, Logical, Mods, NamedKey, chord_of};
use serde_json::Value;

fn oracle(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data/oracles/term/out")
        .join(file)
}

fn describe(k: &KeyInput) -> String {
    match chord_of(k, &KeyboardOpts::default()) {
        Some(KeyOrText::Chord(key)) => key.to_string(),
        Some(KeyOrText::Text(text)) => format!("text {text:?}"),
        None => "none".to_owned(),
    }
}

fn press(
    mods: Mods,
    logical: Logical,
    code: &str,
    text: Option<&str>,
    all_mods: Option<&str>,
    unmodified: Logical,
) -> KeyInput {
    KeyInput {
        code: code.into(),
        logical,
        text: text.map(Into::into),
        text_all_mods: all_mods.map(Into::into),
        unmodified,
        location: Location::Standard,
        mods,
        pressed: true,
        repeat: false,
        press: Default::default(),
    }
}

fn ch(s: &str) -> Logical {
    Logical::Char(s.into())
}

fn named(k: NamedKey) -> Logical {
    Logical::Named(k)
}

#[test]
fn the_19_captured_hyprland_chords_of_09() {
    let none = Mods::empty();
    let (shift, ctrl, alt, sup) = (Mods::SHIFT, Mods::CTRL, Mods::ALT, Mods::SUPER);
    let rows = [
        (
            press(none, ch("a"), "KeyA", Some("a"), Some("a"), ch("a")),
            "text \"a\"",
        ),
        (
            press(shift, ch("A"), "KeyA", Some("A"), Some("A"), ch("a")),
            "text \"A\"",
        ),
        (
            press(ctrl, ch("x"), "KeyX", Some("x"), Some("\u{18}"), ch("x")),
            "C-x",
        ),
        (
            press(ctrl, ch("f"), "KeyF", Some("f"), Some("\u{6}"), ch("f")),
            "C-f",
        ),
        (press(alt, ch("x"), "KeyX", Some("x"), Some("x"), ch("x")), "M-x"),
        (
            press(shift | ctrl, ch("+"), "Equal", Some("+"), Some("+"), ch("=")),
            "C-+",
        ),
        (
            press(shift | alt, ch("<"), "Comma", Some("<"), Some("<"), ch(",")),
            "M-<",
        ),
        (
            press(ctrl, ch(";"), "Semicolon", Some(";"), Some(";"), ch(";")),
            "C-;",
        ),
        (
            press(shift | ctrl, ch("U"), "KeyU", Some("U"), Some("\u{15}"), ch("u")),
            "C-S-u",
        ),
        (
            press(ctrl | alt, ch("/"), "Slash", Some("/"), Some("\u{1f}"), ch("/")),
            "C-M-/",
        ),
        (
            press(
                ctrl,
                named(NamedKey::Enter),
                "Enter",
                Some("\r"),
                Some("\r"),
                named(NamedKey::Enter),
            ),
            "C-RET",
        ),
        (
            press(
                alt,
                named(NamedKey::Space),
                "Space",
                Some(" "),
                Some(" "),
                named(NamedKey::Space),
            ),
            "M-SPC",
        ),
        (
            press(
                none,
                named(NamedKey::F(5)),
                "F5",
                None,
                None,
                named(NamedKey::F(5)),
            ),
            "<f5>",
        ),
        (
            press(
                none,
                named(NamedKey::Escape),
                "Escape",
                Some("\u{1b}"),
                Some("\u{1b}"),
                named(NamedKey::Escape),
            ),
            "ESC",
        ),
        (
            press(
                alt,
                named(NamedKey::ArrowUp),
                "ArrowUp",
                None,
                None,
                named(NamedKey::ArrowUp),
            ),
            "M-<up>",
        ),
        (
            press(
                none,
                named(NamedKey::Tab),
                "Tab",
                Some("\t"),
                Some("\t"),
                named(NamedKey::Tab),
            ),
            "TAB",
        ),
        (
            press(
                shift,
                named(NamedKey::Tab),
                "Tab",
                None,
                None,
                named(NamedKey::Tab),
            ),
            "<backtab>",
        ),
        (
            press(
                none,
                named(NamedKey::Backspace),
                "Backspace",
                Some("\u{8}"),
                Some("\u{8}"),
                named(NamedKey::Backspace),
            ),
            "<backspace>",
        ),
        (press(sup, ch("c"), "KeyC", Some("c"), Some("c"), ch("c")), "s-c"),
    ];
    assert_eq!(rows.len(), 19);
    for (key, expected) in &rows {
        assert_eq!(describe(key), *expected, "{key:?}");
        let mut release = key.clone();
        release.pressed = false;
        assert_eq!(describe(&release), "none", "releases mean nothing");
    }
}

/// Translate the capture harness's key descriptions to ned syntax.
fn typed_keys() -> Vec<String> {
    let text = std::fs::read_to_string(oracle("win-fkr/keys.vk")).expect("the term oracle is imported");
    text.lines()
        .filter_map(|line| line.strip_prefix("key "))
        .map(|spec| {
            let mut out = String::new();
            let mut rest = spec;
            while rest.len() > 2
                && rest.as_bytes()[1] == b'+'
                && matches!(rest.as_bytes()[0], b'C' | b'M' | b'S' | b's')
            {
                out.push_str(&rest[..1]);
                out.push('-');
                rest = &rest[2..];
            }
            out.push_str(match rest {
                "<space>" => "SPC",
                "<return>" => "RET",
                "<tab>" => "TAB",
                "<escape>" => "ESC",
                rest => rest,
            });
            out
        })
        .collect()
}

fn captured_presses() -> Vec<KeyInput> {
    let text =
        std::fs::read_to_string(oracle("win-fkr2/run.keys.jsonl")).expect("the term oracle is imported");
    text.lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("one JSON object per line"))
        .filter(|row| row["pressed"] == Value::Bool(true) && !row["spec_matches"].is_null())
        .map(|row| captured(&row))
        .collect()
}

fn captured(row: &Value) -> KeyInput {
    let string = |field: &str| row[field].as_str().map(Box::from);
    let mods = row["mods"].as_str().expect("mods");
    let held = |name: &str| mods.contains(&format!("{name}: true"));
    let mut flags = Mods::empty();
    for (name, flag) in [
        ("shift", Mods::SHIFT),
        ("ctrl", Mods::CTRL),
        ("alt", Mods::ALT),
        ("sup", Mods::SUPER),
    ] {
        if held(name) {
            flags |= flag;
        }
    }
    KeyInput {
        code: string("code").expect("code"),
        logical: logical(row["logical"].as_str().expect("logical")),
        text: string("text"),
        text_all_mods: string("text_all_mods"),
        unmodified: logical(row["unmodified"].as_str().expect("unmodified")),
        location: match row["location"].as_str() {
            Some("Numpad") => Location::Numpad,
            Some("Left") => Location::Left,
            Some("Right") => Location::Right,
            _ => Location::Standard,
        },
        mods: flags,
        pressed: true,
        repeat: row["repeat"] == Value::Bool(true),
        press: Default::default(),
    }
}

fn logical(debug: &str) -> Logical {
    if let Some(quoted) = debug.strip_prefix("Char(\"").and_then(|s| s.strip_suffix("\")")) {
        return Logical::Char(quoted.replace("\\\\", "\\").replace("\\\"", "\"").into());
    }
    let name = debug
        .strip_prefix("Named(")
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or_else(|| panic!("unexpected logical key {debug}"));
    if let Some(n) = name.strip_prefix("F(").and_then(|s| s.strip_suffix(')')) {
        return Logical::Named(NamedKey::F(n.parse().expect("an F-key number")));
    }
    Logical::Named(match name {
        "Enter" => NamedKey::Enter,
        "Tab" => NamedKey::Tab,
        "Backspace" => NamedKey::Backspace,
        "Escape" => NamedKey::Escape,
        "Space" => NamedKey::Space,
        "Delete" => NamedKey::Delete,
        "Insert" => NamedKey::Insert,
        "Home" => NamedKey::Home,
        "End" => NamedKey::End,
        "PageUp" => NamedKey::PageUp,
        "PageDown" => NamedKey::PageDown,
        "ArrowUp" => NamedKey::ArrowUp,
        "ArrowDown" => NamedKey::ArrowDown,
        "ArrowLeft" => NamedKey::ArrowLeft,
        "ArrowRight" => NamedKey::ArrowRight,
        "Shift" => NamedKey::Shift,
        "Control" => NamedKey::Control,
        "Alt" => NamedKey::Alt,
        "Super" => NamedKey::Super,
        other => panic!("unexpected named key {other}"),
    })
}

const EXPECTED_CHORDS: [&str; 57] = [
    "text \"a\"",
    "text \"A\"",
    "text \"!\"",
    "text \" \"",
    "RET",
    "TAB",
    "<backtab>",
    "<backspace>",
    "ESC",
    "<delete>",
    "<up>",
    "<home>",
    "<f1>",
    "<f5>",
    "text \"1\"",
    "<kp-enter>",
    "C-a",
    "C-e",
    "C-d",
    "C-b",
    "C-o",
    "C-r",
    "C-s",
    "C-g",
    "C-t",
    "C-z",
    "C-\\",
    "C-[",
    "C-m",
    "C-i",
    "C-SPC",
    "C-/",
    "C-RET",
    "C-<backspace>",
    "C-TAB",
    "C-S-a",
    "C-S-u",
    "C-;",
    "C-1",
    "C-.",
    "C-<up>",
    "S-<up>",
    "M-<up>",
    "S-RET",
    "M-RET",
    "M-<backspace>",
    "M-a",
    "M-r",
    "M-s",
    "M-o",
    "M-t",
    "M-n",
    "M-SPC",
    "C-M-a",
    "C-M-/",
    "M-A",
    "s-c",
];

#[test]
fn the_57_captured_winit_vectors_of_g_term() {
    let typed = typed_keys();
    let captures = captured_presses();
    assert_eq!(typed.len(), 57);
    assert_eq!(captures.len(), 57);

    let mut identical = 0;
    for ((spec, real), expected) in typed.iter().zip(&captures).zip(EXPECTED_CHORDS) {
        let synthetic = KeyInput::spec(spec);
        assert_eq!(synthetic.len(), 1, "`{spec}` is one key");
        let synthetic = &synthetic[0];
        if synthetic == real {
            identical += 1;
        } else {
            // The one known difference: winit strips Num Lock in `key_without_modifiers()`.
            assert_eq!(
                spec, "<kp-1>",
                "{spec}: synthetic {synthetic:?} vs captured {real:?}"
            );
            assert_eq!(real.unmodified, Logical::Named(NamedKey::End));
            let with_capture_quirk = KeyInput {
                unmodified: real.unmodified.clone(),
                ..synthetic.clone()
            };
            assert_eq!(&with_capture_quirk, real, "only `unmodified` differs");
        }
        assert_eq!(describe(real), expected, "chord of the captured `{spec}`");
        assert_eq!(describe(synthetic), expected, "chord of the synthetic `{spec}`");
    }
    assert_eq!(identical, 56);
}
