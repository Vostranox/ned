// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Convert winit key events to `KeyInput`. Keep keymap normalization in
//! `ned_display::chord_of` so the headless harness shares it.

use ned_display::{KeyInput, Location, Logical, Mods, NamedKey};
use winit::event::{ElementState, KeyEvent, Modifiers};
use winit::keyboard::{Key, KeyLocation, ModifiersState, NamedKey as WinitNamed, PhysicalKey, SmolStr};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

/// A private field prevents tests from constructing winit's `KeyEvent`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeyEventFields {
    pub physical_key: PhysicalKey,
    /// The key as the layout produced it (Shift and AltGr applied, Control not).
    pub logical_key: Key,
    /// The text the key produces. On Wayland, pressing `x` with Control held still gives `Some("x")`.
    pub text: Option<SmolStr>,
    pub location: KeyLocation,
    pub state: ElementState,
    pub repeat: bool,
    /// The text with every modifier applied (xkb transforms `x` with Control held to `"\u{18}"`).
    pub text_with_all_modifiers: Option<SmolStr>,
    pub key_without_modifiers: Key,
}

pub fn fields_of(event: &KeyEvent) -> KeyEventFields {
    let (text_with_all_modifiers, key_without_modifiers) = supplement(event);
    KeyEventFields {
        physical_key: event.physical_key,
        logical_key: event.logical_key.clone(),
        text: event.text.clone(),
        location: event.location,
        state: event.state,
        repeat: event.repeat,
        text_with_all_modifiers,
        key_without_modifiers,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn supplement(event: &KeyEvent) -> (Option<SmolStr>, Key) {
    (
        event.text_with_all_modifiers().map(SmolStr::new),
        event.key_without_modifiers(),
    )
}

/// winit only exposes the modifier supplement on desktop platforms.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn supplement(event: &KeyEvent) -> (Option<SmolStr>, Key) {
    (event.text.clone(), event.logical_key.clone())
}

/// Right Option supplies layout characters on macOS. winit still reports Alt for them.
fn key_modifiers(key: &Key, state: ModifiersState, right_option: bool) -> Mods {
    let mut mods = modifiers(state);
    if right_option
        && !state.control_key()
        && !state.super_key()
        && matches!(key, Key::Character(_) | Key::Dead(_))
    {
        mods.remove(Mods::ALT);
    }
    mods
}

pub fn to_key_input(fields: &KeyEventFields, mods: Modifiers) -> KeyInput {
    use winit::keyboard::ModifiersKeyState::Pressed;
    let right_option =
        cfg!(target_os = "macos") && mods.ralt_state() == Pressed && mods.lalt_state() != Pressed;
    KeyInput {
        code: code_name(fields.physical_key),
        logical: logical(&fields.logical_key),
        text: fields.text.as_deref().map(Box::from),
        text_all_mods: fields.text_with_all_modifiers.as_deref().map(Box::from),
        unmodified: logical(&fields.key_without_modifiers),
        location: location(fields.location),
        mods: key_modifiers(&fields.logical_key, mods.state(), right_option),
        pressed: fields.state == ElementState::Pressed,
        repeat: fields.repeat,
        press: Default::default(),
    }
}

fn code_name(key: PhysicalKey) -> Box<str> {
    match key {
        // winit's `KeyCode` variants are named after the W3C `code` values and derive `Debug` without
        // fields, so their debug form is exactly the W3C name.
        PhysicalKey::Code(code) => format!("{code:?}").into(),
        PhysicalKey::Unidentified(_) => "Unidentified".into(),
    }
}

fn logical(key: &Key) -> Logical {
    match key {
        Key::Character(text) => Logical::Char(text.as_str().into()),
        Key::Named(named) => Logical::Named(named_key(*named)),
        Key::Dead(c) => Logical::Dead(*c),
        Key::Unidentified(_) => Logical::Unidentified,
    }
}

fn named_key(key: WinitNamed) -> NamedKey {
    match key {
        WinitNamed::Enter => NamedKey::Enter,
        WinitNamed::Tab => NamedKey::Tab,
        WinitNamed::Backspace => NamedKey::Backspace,
        WinitNamed::Escape => NamedKey::Escape,
        WinitNamed::Space => NamedKey::Space,
        WinitNamed::Delete => NamedKey::Delete,
        WinitNamed::Insert => NamedKey::Insert,
        WinitNamed::Home => NamedKey::Home,
        WinitNamed::End => NamedKey::End,
        WinitNamed::PageUp => NamedKey::PageUp,
        WinitNamed::PageDown => NamedKey::PageDown,
        WinitNamed::ArrowUp => NamedKey::ArrowUp,
        WinitNamed::ArrowDown => NamedKey::ArrowDown,
        WinitNamed::ArrowLeft => NamedKey::ArrowLeft,
        WinitNamed::ArrowRight => NamedKey::ArrowRight,
        WinitNamed::Shift => NamedKey::Shift,
        WinitNamed::Control => NamedKey::Control,
        WinitNamed::Alt => NamedKey::Alt,
        WinitNamed::Super | WinitNamed::Meta | WinitNamed::Hyper => NamedKey::Super,
        WinitNamed::CapsLock => NamedKey::CapsLock,
        WinitNamed::NumLock => NamedKey::NumLock,
        WinitNamed::ScrollLock => NamedKey::ScrollLock,
        WinitNamed::PrintScreen => NamedKey::PrintScreen,
        WinitNamed::Pause => NamedKey::Pause,
        WinitNamed::ContextMenu => NamedKey::ContextMenu,
        other => function_key(other).map_or(NamedKey::Other, NamedKey::F),
    }
}

fn function_key(key: WinitNamed) -> Option<u8> {
    const KEYS: [WinitNamed; 35] = [
        WinitNamed::F1,
        WinitNamed::F2,
        WinitNamed::F3,
        WinitNamed::F4,
        WinitNamed::F5,
        WinitNamed::F6,
        WinitNamed::F7,
        WinitNamed::F8,
        WinitNamed::F9,
        WinitNamed::F10,
        WinitNamed::F11,
        WinitNamed::F12,
        WinitNamed::F13,
        WinitNamed::F14,
        WinitNamed::F15,
        WinitNamed::F16,
        WinitNamed::F17,
        WinitNamed::F18,
        WinitNamed::F19,
        WinitNamed::F20,
        WinitNamed::F21,
        WinitNamed::F22,
        WinitNamed::F23,
        WinitNamed::F24,
        WinitNamed::F25,
        WinitNamed::F26,
        WinitNamed::F27,
        WinitNamed::F28,
        WinitNamed::F29,
        WinitNamed::F30,
        WinitNamed::F31,
        WinitNamed::F32,
        WinitNamed::F33,
        WinitNamed::F34,
        WinitNamed::F35,
    ];
    let index = KEYS.iter().position(|k| *k == key)?;
    u8::try_from(index + 1).ok()
}

fn location(location: KeyLocation) -> Location {
    match location {
        KeyLocation::Standard => Location::Standard,
        KeyLocation::Left => Location::Left,
        KeyLocation::Right => Location::Right,
        KeyLocation::Numpad => Location::Numpad,
    }
}

pub fn modifiers(state: ModifiersState) -> Mods {
    let mut mods = Mods::empty();
    mods.set(Mods::SHIFT, state.shift_key());
    mods.set(Mods::CTRL, state.control_key());
    mods.set(Mods::ALT, state.alt_key());
    mods.set(Mods::SUPER, state.super_key());
    mods
}

#[test]
fn right_option_types_layout_text_and_dead_keys_but_keeps_shortcuts() {
    let alt = ModifiersState::ALT;
    let brace = Key::Character("{".into());
    assert_eq!(key_modifiers(&brace, alt, true), Mods::empty());
    assert_eq!(key_modifiers(&Key::Dead(Some('´')), alt, true), Mods::empty());
    assert_eq!(key_modifiers(&brace, alt, false), Mods::ALT);
    assert_eq!(
        key_modifiers(&Key::Named(WinitNamed::ArrowLeft), alt, true),
        Mods::ALT
    );
}
