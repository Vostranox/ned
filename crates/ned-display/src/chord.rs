// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Key normalization shared by the UI and the headless harness.
//! Keep Return, Tab and Escape distinct from Control+M, Control+I and Control+[.

use crate::input::{KeyInput, KeyOrText, Location, Logical, Mods, NamedKey};
use crate::keys::{FnKey, Key, KeyCode, us_char};

/// The ordered, nonempty set of keyboard chords that can interrupt the core before keymap lookup.
#[derive(Debug, PartialEq, Eq)]
pub struct InterruptKeys(Vec<Key>);

impl Default for InterruptKeys {
    fn default() -> Self {
        Self(vec![Key::new(KeyCode::Char('g'), Mods::CTRL)])
    }
}

impl std::ops::Deref for InterruptKeys {
    type Target = [Key];

    fn deref(&self) -> &[Key] {
        &self.0
    }
}

impl InterruptKeys {
    /// Converts keymap fallbacks to the chords [`chord_of`] actually sends.
    pub fn new(mut keys: Vec<Key>) -> Result<Self, String> {
        if keys.is_empty() {
            return Err("Choose at least one interrupt key.".into());
        }
        for key in &mut keys {
            let mods = key.mods();
            *key = match key.code() {
                KeyCode::Char('\x7f') => Key::new(KeyCode::Fn(FnKey::Backspace), mods),
                KeyCode::Fn(FnKey::DeleteChar) => Key::new(KeyCode::Fn(FnKey::Delete), mods),
                KeyCode::Fn(FnKey::Mouse1) => {
                    return Err(format!(
                        "Choose a keyboard key to interrupt. {key} is a mouse button."
                    ));
                }
                // Shift+Tab arrives as `<backtab>` without its Shift.
                KeyCode::Fn(FnKey::Backtab) if mods.contains(Mods::SHIFT) => {
                    return Err(format!(
                        "Choose a keyboard key to interrupt. A keyboard cannot send {key}."
                    ));
                }
                KeyCode::Char('\r' | '\t' | '\x1b' | ' ') => *key,
                KeyCode::Char(c)
                    if c.is_control() || (mods.contains(Mods::SHIFT) && !c.is_ascii_alphabetic()) =>
                {
                    return Err(format!(
                        "Choose a keyboard key to interrupt. A keyboard cannot send {key}."
                    ));
                }
                _ => *key,
            };
        }
        Ok(Self(keys))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyboardOpts {
    /// Use the physical key's US-QWERTY character for commands on non-Latin layouts.
    pub physical_fallback: bool,
    /// Windows: printable text typed with Control+Alt is AltGr text, not a `C-M-` chord.
    pub ctrl_alt_is_altgr: bool,
}

impl Default for KeyboardOpts {
    fn default() -> Self {
        Self {
            physical_fallback: true,
            ctrl_alt_is_altgr: false,
        }
    }
}

/// Leave dead keys without a command modifier to xkb for composition.
pub fn chord_of(k: &KeyInput, o: &KeyboardOpts) -> Option<KeyOrText> {
    if !k.pressed {
        return None;
    }
    let mods = k.mods;
    let command = mods.has_command();
    match &k.logical {
        Logical::Named(NamedKey::Space) if mods.is_empty() => Some(KeyOrText::Text(" ".into())),
        Logical::Named(NamedKey::Space) => Some(KeyOrText::Chord(Key::new(KeyCode::Char(' '), mods))),
        Logical::Named(named) => {
            let code = match (named, k.location) {
                (NamedKey::Enter, location) if location != Location::Numpad => KeyCode::Char('\r'),
                (NamedKey::Tab, _) => KeyCode::Char('\t'),
                (NamedKey::Escape, _) => KeyCode::Char('\x1b'),
                (named, location) => KeyCode::Fn(fn_key(*named, location)?),
            };
            Some(KeyOrText::Chord(Key::new(code, mods)))
        }
        Logical::Char(s) if mods == Mods::SHIFT && (s.as_ref() == " " || k.text.as_deref() == Some(" ")) => {
            Some(KeyOrText::Chord(Key::new(KeyCode::Char(' '), mods)))
        }
        Logical::Char(s) if !command || altgr_text(k, o) => {
            let text = k.text.clone().unwrap_or_else(|| s.clone());
            Some(KeyOrText::Text(text))
        }
        Logical::Char(s) => {
            let c = s.chars().next()?;
            let c = if c.is_ascii_graphic() {
                c
            } else {
                fallback(k, o).unwrap_or(c)
            };
            Some(KeyOrText::Chord(command_chord(c, mods)))
        }
        Logical::Dead(_) | Logical::Unidentified if command => {
            let c = fallback(k, o)?;
            Some(KeyOrText::Chord(command_chord(c, mods)))
        }
        Logical::Dead(_) | Logical::Unidentified => None,
    }
}

/// Only ASCII letters keep Shift. For symbols the layout has already applied it.
fn command_chord(c: char, mods: Mods) -> Key {
    let mods = if c.is_ascii_alphabetic() {
        mods
    } else {
        mods - Mods::SHIFT
    };
    Key::new(KeyCode::Char(c), mods)
}

fn fallback(k: &KeyInput, o: &KeyboardOpts) -> Option<char> {
    o.physical_fallback
        .then(|| us_char(&k.code, k.mods.contains(Mods::SHIFT)))
        .flatten()
}

fn altgr_text(k: &KeyInput, o: &KeyboardOpts) -> bool {
    o.ctrl_alt_is_altgr
        && k.mods.contains(Mods::CTRL | Mods::ALT)
        && !k.mods.contains(Mods::SUPER)
        && k.text
            .as_deref()
            .is_some_and(|t| !t.is_empty() && !t.chars().any(char::is_control))
}

fn fn_key(named: NamedKey, location: Location) -> Option<FnKey> {
    Some(match named {
        NamedKey::Enter if location == Location::Numpad => FnKey::KpEnter,
        NamedKey::Backspace => FnKey::Backspace,
        NamedKey::Delete => FnKey::Delete,
        NamedKey::Insert => FnKey::Insert,
        NamedKey::Home => FnKey::Home,
        NamedKey::End => FnKey::End,
        NamedKey::PageUp => FnKey::Prior,
        NamedKey::PageDown => FnKey::Next,
        NamedKey::ArrowUp => FnKey::Up,
        NamedKey::ArrowDown => FnKey::Down,
        NamedKey::ArrowLeft => FnKey::Left,
        NamedKey::ArrowRight => FnKey::Right,
        NamedKey::F(n) => FnKey::F(n),
        NamedKey::ContextMenu => FnKey::Menu,
        NamedKey::PrintScreen => FnKey::Print,
        NamedKey::Pause => FnKey::Pause,
        NamedKey::Enter
        | NamedKey::Tab
        | NamedKey::Escape
        | NamedKey::Space
        | NamedKey::Shift
        | NamedKey::Control
        | NamedKey::Alt
        | NamedKey::Super
        | NamedKey::CapsLock
        | NamedKey::NumLock
        | NamedKey::ScrollLock
        | NamedKey::Other => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_spellings_match_the_keyboard_event() {
        for (binding, press) in [
            ("DEL", "<backspace>"),
            ("C-DEL", "C-<backspace>"),
            ("<deletechar>", "<delete>"),
            ("M-<deletechar>", "M-<delete>"),
            ("<backtab>", "S-TAB"),
            ("S-SPC", "S-SPC"),
            ("C-S-u", "C-S-u"),
            ("q", "q"),
        ] {
            let parsed = crate::keys::parse_keys(binding).unwrap();
            let keys = InterruptKeys::new(parsed.keys().to_vec()).unwrap();
            let chord = chord_of(&KeyInput::spec(press)[0], &KeyboardOpts::default()).unwrap();
            assert!(chord.interrupts(&keys), "{binding} must match {press}");
        }
    }

    #[test]
    fn interrupt_spellings_a_keyboard_cannot_send_are_refused() {
        for binding in ["S-<backtab>", "C-S-<backtab>", "S-1", "C-<mouse-1>"] {
            let parsed = crate::keys::parse_keys(binding).unwrap();
            let refused = InterruptKeys::new(parsed.keys().to_vec());
            assert!(refused.is_err(), "{binding} was accepted");
        }
        let press = chord_of(&KeyInput::spec("C-S-TAB")[0], &KeyboardOpts::default()).unwrap();
        assert_eq!(press.key().map(|k| k.to_string()).as_deref(), Some("C-<backtab>"));
    }

    #[test]
    fn non_latin_layouts_fall_back_to_the_physical_key() {
        let opts = KeyboardOpts::default();
        let mut cyrillic = KeyInput::spec("C-x")[0].clone();
        cyrillic.logical = Logical::Char("ч".into());
        cyrillic.text = Some("ч".into());
        assert_eq!(
            chord_of(&cyrillic, &opts),
            Some(KeyOrText::Chord(Key::new(KeyCode::Char('x'), Mods::CTRL)))
        );
        cyrillic.mods = Mods::empty();
        assert_eq!(chord_of(&cyrillic, &opts), Some(KeyOrText::Text("ч".into())));

        let mut dead = KeyInput::spec("M-e")[0].clone();
        dead.logical = Logical::Dead(Some('\u{301}'));
        assert_eq!(
            chord_of(&dead, &opts),
            Some(KeyOrText::Chord(Key::new(KeyCode::Char('e'), Mods::ALT)))
        );
        dead.mods = Mods::empty();
        assert_eq!(chord_of(&dead, &opts), None);
    }

    #[test]
    fn altgr_text_on_windows() {
        let mut at = KeyInput::spec("C-M-q")[0].clone();
        at.logical = Logical::Char("@".into());
        at.text = Some("@".into());
        let windows = KeyboardOpts {
            ctrl_alt_is_altgr: true,
            ..KeyboardOpts::default()
        };
        assert_eq!(chord_of(&at, &windows), Some(KeyOrText::Text("@".into())));
        assert_eq!(
            chord_of(&at, &KeyboardOpts::default()),
            Some(KeyOrText::Chord(Key::new(
                KeyCode::Char('@'),
                Mods::CTRL | Mods::ALT
            )))
        );
    }
}
