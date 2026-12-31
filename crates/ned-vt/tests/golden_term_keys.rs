// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! For legacy Ctrl chords that libghostty encodes as CSI u, compare against the xterm reference.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::fmt::Write as _;

use golden::{bless, repo_path};
use ned_display::input::{KeyInput, Logical, NamedKey};
use ned_vt::{
    Effects, KeyAction, KeyEncoding, TermConfig, TerminalBackend, VtInputModes, VtKey, VtMods, VtTerminal,
};

#[path = "support/golden.rs"]
mod golden;

const MODES: &[(&str, &[u8])] = &[
    ("legacy", b""),
    ("decckm+deckpam", b"\x1b[?1h\x1b="),
    ("kitty=1", b"\x1b[>1u"),
    ("kitty=5", b"\x1b[=5u"),
    ("kitty=3", b"\x1b[>3u"),
    ("kitty=31", b"\x1b[>31u"),
    ("mok2", b"\x1b[>4;2m"),
];

/// The Ctrl-punctuation chords libghostty encodes as CSI u in legacy mode.
const PUNCTUATION: &str = "`-=;',.!@#$%&*()+{}|:\"<>";

fn modes_after(negotiation: &[u8]) -> VtInputModes {
    let mut terminal = VtTerminal::new(&TermConfig::default()).unwrap();
    terminal.feed(negotiation, &mut Effects::default());
    terminal.input_modes()
}

fn ned_entry(emacs: &str) -> String {
    let (chord, event) = emacs.split_once(' ').unwrap_or((emacs, ""));
    let (mods, name) = chord.split_at(chord.find('<').unwrap_or(0));
    let named = match name {
        "<return>" => "RET",
        "<tab>" => "TAB",
        "<escape>" => "ESC",
        _ => return emacs.to_owned(),
    };
    let space = if event.is_empty() { "" } else { " " };
    format!("{mods}{named}{space}{event}")
}

fn key_input(entry: &str) -> KeyInput {
    let (spec, event) = entry.split_once(' ').unwrap_or((entry, ""));
    let mut key = KeyInput::spec(spec).into_iter().next().expect("one key");
    match event {
        "release" => key = key.released(),
        "repeat" => key.repeat = true,
        _ => {}
    }
    key
}

fn vt_key(key: &KeyInput) -> VtKey<'_> {
    VtKey {
        code: &key.code,
        action: match (key.pressed, key.repeat) {
            (false, _) => KeyAction::Release,
            (true, true) => KeyAction::Repeat,
            (true, false) => KeyAction::Press,
        },
        mods: VtMods::from_bits_truncate(key.mods.bits()),
        text: key.text.as_deref(),
        text_all_mods: key.text_all_mods.as_deref(),
        unshifted: match &key.unmodified {
            Logical::Char(text) => text.chars().next(),
            Logical::Named(NamedKey::Space) => Some(' '),
            _ => None,
        },
        composing: matches!(key.logical, Logical::Dead(_)),
    }
}

fn encode(encoder: &mut ned_vt::KeyEncoder, modes: &VtInputModes, key: &KeyInput) -> String {
    let mut out = Vec::new();
    let sent = encoder.encode(modes, &vt_key(key), &mut out).unwrap();
    assert_eq!(sent, !out.is_empty());
    notation(&out)
}

fn notation(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "(none)".to_owned();
    }
    let mut out = String::new();
    for c in String::from_utf8_lossy(bytes).chars() {
        match c {
            '\u{1b}' => out.push_str("ESC"),
            '\u{7f}' => out.push_str("DEL"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            ' ' => out.push('␠'),
            c if u32::from(c) < 0x20 => {
                out.push('^');
                out.push(char::from(b'@' + u8::try_from(u32::from(c)).unwrap()));
            }
            c => out.push(c),
        }
    }
    out
}

struct Entry {
    mode: String,
    key: String,
    ghostty: String,
    reference: Option<String>,
}

fn matrix() -> Vec<Entry> {
    let text = std::fs::read_to_string(repo_path("tests/data/oracles/term/logs/keys.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let field = |e: &serde_json::Value, name: &str| e[name].as_str().map(str::to_owned);
    json.as_array()
        .unwrap()
        .iter()
        .map(|e| Entry {
            mode: field(e, "mode").unwrap(),
            key: ned_entry(&field(e, "key").unwrap()),
            ghostty: field(e, "ghostty").unwrap(),
            reference: field(e, "expected").filter(|r| !r.is_empty()),
        })
        .collect()
}

fn is_csi_u_notation(bytes: &str) -> bool {
    bytes.starts_with("ESC[") && bytes.ends_with('u')
}

#[test]
fn a_shifted_letter_stays_text_while_vi_changes_keyboard_modes() {
    let modes = modes_after(b"\x1b[>4;2m");
    let mut encoder = ned_vt::KeyEncoder::new().unwrap();
    assert_eq!(encode(&mut encoder, &modes, &key_input("H")), "H");
    assert_eq!(encode(&mut encoder, &modes, &key_input("H repeat")), "H");
    assert_eq!(encode(&mut encoder, &modes, &key_input("H release")), "(none)");
}

#[test]
fn the_research_matrix_and_the_legacy_chords() {
    let mut encoder = ned_vt::KeyEncoder::new().unwrap();
    let mut golden = String::new();
    let mut problems = Vec::new();
    let entries = matrix();
    assert_eq!(
        entries.len(),
        7 * 72,
        "62 chords and 10 releases or repeats in each of 7 modes"
    );
    let keys = |mode: &str| {
        entries
            .iter()
            .filter(|e| e.mode == mode)
            .map(|e| &e.key)
            .collect::<Vec<_>>()
    };
    let expected = keys(MODES[0].0);
    assert_eq!(expected.len(), 72);
    for (mode, negotiation) in MODES {
        assert_eq!(keys(mode), expected, "key and event matrix for {mode}");
        let modes = modes_after(negotiation);
        for entry in entries.iter().filter(|e| e.mode == *mode) {
            let got = encode(&mut encoder, &modes, &key_input(&entry.key));
            let legacy_fix = modes.legacy_keyboard() && is_csi_u_notation(&entry.ghostty);
            let want = if *mode == "mok2" && entry.key == "A" {
                // Shift produced the letter, so it is already accounted for.
                entry.key.clone()
            } else if legacy_fix {
                entry.reference.clone().expect("the reference of a legacy chord")
            } else {
                entry.ghostty.clone()
            };
            if got != want {
                problems.push(format!("{mode} {}: got {got}, want {want}", entry.key));
            }
            writeln!(golden, "{mode}\t{}\t{got}", entry.key).unwrap();
        }
    }
    let legacy = modes_after(b"");
    for alt in ["", "M-"] {
        for symbol in PUNCTUATION.chars() {
            let chord = format!("C-{alt}{symbol}");
            let key = key_input(&chord);
            let got = encode(&mut encoder, &legacy, &key);
            let mut want = if alt.is_empty() { Vec::new() } else { vec![0x1b] };
            want.extend_from_slice(key.text_all_mods.as_deref().unwrap_or_default().as_bytes());
            if got != notation(&want) || is_csi_u_notation(&got) {
                problems.push(format!("legacy {chord}: got {got}, want {}", notation(&want)));
            }
            writeln!(golden, "legacy-chord\t{chord}\t{got}").unwrap();
        }
    }
    assert!(
        problems.is_empty(),
        "{} mismatches:\n{}",
        problems.len(),
        problems.join("\n")
    );
    check_golden(&golden);
}

fn check_golden(actual: &str) {
    let path = repo_path("tests/data/vt/term-keys.golden");
    if bless() {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected =
        std::fs::read_to_string(&path).expect("tests/data/vt/term-keys.golden (bless with NED_BLESS=1)");
    let changed: Vec<_> = expected
        .lines()
        .zip(actual.lines())
        .filter(|(e, a)| e != a)
        .map(|(e, a)| format!("- {e}\n+ {a}"))
        .collect();
    assert!(
        changed.is_empty() && expected.lines().count() == actual.lines().count(),
        "the encoder changed:\n{}",
        changed.join("\n")
    );
}
