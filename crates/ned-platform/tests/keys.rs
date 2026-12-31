// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Tests use `KeyEventFields` because winit's `KeyEvent` cannot be constructed here.

#![cfg(feature = "gui")]

use std::path::Path;

use ned_display::{
    KeyInput, KeyOrText, KeyboardOpts, Location, Logical, Mods, NamedKey as NedNamed, chord_of,
};
use ned_platform::gui::keys::{KeyEventFields, to_key_input};
use serde_json::Value;
use winit::event::ElementState;
use winit::keyboard::{Key, KeyCode, KeyLocation, ModifiersState, NamedKey, PhysicalKey, SmolStr};

fn describe(k: &KeyInput) -> String {
    match chord_of(k, &KeyboardOpts::default()) {
        Some(KeyOrText::Chord(key)) => key.to_string(),
        Some(KeyOrText::Text(text)) => format!("text {text:?}"),
        None => "none".to_owned(),
    }
}

const CODES: &[(&str, KeyCode)] = &[
    ("AltLeft", KeyCode::AltLeft),
    ("ArrowUp", KeyCode::ArrowUp),
    ("Backslash", KeyCode::Backslash),
    ("Backspace", KeyCode::Backspace),
    ("BracketLeft", KeyCode::BracketLeft),
    ("Comma", KeyCode::Comma),
    ("ControlLeft", KeyCode::ControlLeft),
    ("Delete", KeyCode::Delete),
    ("Digit1", KeyCode::Digit1),
    ("Enter", KeyCode::Enter),
    ("Equal", KeyCode::Equal),
    ("Escape", KeyCode::Escape),
    ("F1", KeyCode::F1),
    ("F5", KeyCode::F5),
    ("Home", KeyCode::Home),
    ("KeyA", KeyCode::KeyA),
    ("KeyB", KeyCode::KeyB),
    ("KeyC", KeyCode::KeyC),
    ("KeyD", KeyCode::KeyD),
    ("KeyE", KeyCode::KeyE),
    ("KeyF", KeyCode::KeyF),
    ("KeyG", KeyCode::KeyG),
    ("KeyI", KeyCode::KeyI),
    ("KeyM", KeyCode::KeyM),
    ("KeyN", KeyCode::KeyN),
    ("KeyO", KeyCode::KeyO),
    ("KeyR", KeyCode::KeyR),
    ("KeyS", KeyCode::KeyS),
    ("KeyT", KeyCode::KeyT),
    ("KeyU", KeyCode::KeyU),
    ("KeyX", KeyCode::KeyX),
    ("KeyZ", KeyCode::KeyZ),
    ("Numpad1", KeyCode::Numpad1),
    ("NumpadEnter", KeyCode::NumpadEnter),
    ("Period", KeyCode::Period),
    ("Semicolon", KeyCode::Semicolon),
    ("ShiftLeft", KeyCode::ShiftLeft),
    ("Slash", KeyCode::Slash),
    ("Space", KeyCode::Space),
    ("SuperLeft", KeyCode::SuperLeft),
    ("Tab", KeyCode::Tab),
];

const NAMED: &[(&str, NamedKey, NedNamed)] = &[
    ("Alt", NamedKey::Alt, NedNamed::Alt),
    ("ArrowUp", NamedKey::ArrowUp, NedNamed::ArrowUp),
    ("Backspace", NamedKey::Backspace, NedNamed::Backspace),
    ("Control", NamedKey::Control, NedNamed::Control),
    ("Delete", NamedKey::Delete, NedNamed::Delete),
    ("End", NamedKey::End, NedNamed::End),
    ("Enter", NamedKey::Enter, NedNamed::Enter),
    ("Escape", NamedKey::Escape, NedNamed::Escape),
    ("F(1)", NamedKey::F1, NedNamed::F(1)),
    ("F(5)", NamedKey::F5, NedNamed::F(5)),
    ("Home", NamedKey::Home, NedNamed::Home),
    ("Shift", NamedKey::Shift, NedNamed::Shift),
    ("Space", NamedKey::Space, NedNamed::Space),
    ("Super", NamedKey::Super, NedNamed::Super),
    ("Tab", NamedKey::Tab, NedNamed::Tab),
];

fn parse_key(recorded: &str) -> (Key, Logical) {
    if let Some(quoted) = recorded
        .strip_prefix("Char(\"")
        .and_then(|r| r.strip_suffix("\")"))
    {
        // The recorder printed the character with Rust's debug escapes.
        let text = quoted.replace("\\\\", "\\").replace("\\\"", "\"");
        return (Key::Character(text.as_str().into()), Logical::Char(text.into()));
    }
    let name = recorded
        .strip_prefix("Named(")
        .and_then(|r| r.strip_suffix(')'))
        .unwrap_or_else(|| panic!("unknown key {recorded}"));
    let (_, winit, ned) = NAMED
        .iter()
        .find(|(n, _, _)| *n == name)
        .unwrap_or_else(|| panic!("unknown named key {name}"));
    (Key::Named(*winit), Logical::Named(*ned))
}

fn parse_location(recorded: &str) -> (KeyLocation, Location) {
    match recorded {
        "Standard" => (KeyLocation::Standard, Location::Standard),
        "Left" => (KeyLocation::Left, Location::Left),
        "Right" => (KeyLocation::Right, Location::Right),
        "Numpad" => (KeyLocation::Numpad, Location::Numpad),
        other => panic!("unknown location {other}"),
    }
}

fn parse_mods(recorded: &str) -> (ModifiersState, Mods) {
    let held = |name: &str| recorded.contains(&format!("{name}: true"));
    let mut state = ModifiersState::empty();
    let mut mods = Mods::empty();
    for (name, winit, ned) in [
        ("shift", ModifiersState::SHIFT, Mods::SHIFT),
        ("ctrl", ModifiersState::CONTROL, Mods::CTRL),
        ("alt", ModifiersState::ALT, Mods::ALT),
        ("sup", ModifiersState::SUPER, Mods::SUPER),
    ] {
        if held(name) {
            state |= winit;
            mods |= ned;
        }
    }
    (state, mods)
}

fn text(event: &Value, field: &str) -> Option<String> {
    event[field].as_str().map(str::to_owned)
}

fn field<'a>(event: &'a Value, name: &str) -> &'a str {
    event[name]
        .as_str()
        .unwrap_or_else(|| panic!("the capture has no `{name}`"))
}

fn flag(event: &Value, name: &str) -> bool {
    event[name]
        .as_bool()
        .unwrap_or_else(|| panic!("the capture has no `{name}`"))
}

fn captured(event: &Value) -> (KeyEventFields, ModifiersState, KeyInput) {
    let code_name = field(event, "code");
    let (_, code) = CODES
        .iter()
        .find(|(n, _)| *n == code_name)
        .unwrap_or_else(|| panic!("unknown code {code_name}"));
    let (logical_key, logical) = parse_key(field(event, "logical"));
    let (key_without_modifiers, unmodified) = parse_key(field(event, "unmodified"));
    let (key_location, location) = parse_location(field(event, "location"));
    let (state, mods) = parse_mods(field(event, "mods"));
    let pressed = flag(event, "pressed");
    let repeat = flag(event, "repeat");
    let fields = KeyEventFields {
        physical_key: PhysicalKey::Code(*code),
        logical_key,
        text: text(event, "text").map(SmolStr::from),
        location: key_location,
        state: if pressed {
            ElementState::Pressed
        } else {
            ElementState::Released
        },
        repeat,
        text_with_all_modifiers: text(event, "text_all_mods").map(SmolStr::from),
        key_without_modifiers,
    };
    let recorded = KeyInput {
        code: code_name.into(),
        logical,
        text: text(event, "text").map(Into::into),
        text_all_mods: text(event, "text_all_mods").map(Into::into),
        unmodified,
        location,
        mods,
        pressed,
        repeat,
        press: Default::default(),
    };
    (fields, state, recorded)
}

#[test]
fn real_winit_captures_convert_field_by_field() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/term/out");
    let mut events = 0;
    let mut chords = 0;
    for capture in ["win-fkr/run.keys.jsonl", "win-fkr2/run.keys.jsonl"] {
        let log = std::fs::read_to_string(dir.join(capture)).unwrap();
        for line in log.lines() {
            let event: Value = serde_json::from_str(line).unwrap();
            let (fields, mods, recorded) = captured(&event);
            let input = to_key_input(&fields, mods.into());
            assert_eq!(input, recorded, "{line}");
            events += 1;
            if event["pressed"].as_bool() == Some(true) && !event["spec_matches"].is_null() {
                let description = event["desc"]
                    .as_str()
                    .unwrap()
                    .replace("<return>", "RET")
                    .replace("<tab>", "TAB")
                    .replace("<escape>", "ESC");
                let description = description.as_str();
                let synthetic = KeyInput::spec(description);
                let synthetic = synthetic.last().unwrap();
                assert_eq!(describe(&input), describe(synthetic), "{description}");
                chords += 1;
            }
        }
    }
    assert_eq!(events, 423);
    assert_eq!(chords, 113, "56 + 57 described chords in the two captures");
}
