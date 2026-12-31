// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! libghostty can emit CSI u for Ctrl chords even when no keyboard protocol was
//! negotiated. Legacy programs may print the tail of the sequence as text.

bitflags::bitflags! {
    /// Modifiers, with the bit values of `ned_display::Mods`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct VtMods: u8 {
        const SHIFT = 1;
        const CTRL = 1 << 1;
        const ALT = 1 << 2;
        const SUPER = 1 << 3;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum KeyAction {
    #[default]
    Press,
    Repeat,
    Release,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct VtKey<'a> {
    /// The physical key as its W3C `code` name ("KeyA", "NumpadEnter"); unknown names encode by text.
    pub code: &'a str,
    pub action: KeyAction,
    pub mods: VtMods,
    /// The text the key produces with Shift and AltGr applied, not Ctrl (`KeyEvent::text`).
    pub text: Option<&'a str>,
    /// The text with every modifier applied (xkb's Control transform maps `x` to `"\u{18}"`).
    pub text_all_mods: Option<&'a str>,
    /// The first character of the key without modifiers (space for the space bar).
    pub unshifted: Option<char>,
    /// A dead key waiting for its next key.
    pub composing: bool,
}

/// Legacy keyboards have no Super key, so Super chords send nothing.
/// These exceptions extend herdr's table and apply only if no keyboard protocol was negotiated.
pub fn legacy_key<'a>(key: &VtKey<'a>) -> Option<VtKey<'a>> {
    if key.mods.contains(VtMods::SUPER) {
        return None;
    }
    let mut key = *key;
    let alt = key.mods & VtMods::ALT;
    let enter = matches!(key.code, "Enter" | "NumpadEnter");
    if enter && key.mods.intersects(VtMods::CTRL | VtMods::SHIFT) {
        key.mods = alt;
        return Some(key);
    }
    if !key.mods.contains(VtMods::CTRL) {
        return Some(key);
    }
    if key.code == "Tab" && !key.mods.contains(VtMods::SHIFT) {
        key.mods = alt;
        return Some(key);
    }
    let base = key.unshifted.unwrap_or_default();
    if key.mods.contains(VtMods::SHIFT) && base.is_ascii_lowercase() {
        key.mods.remove(VtMods::SHIFT);
        key.text = Some(ascii_letter(base));
    }
    if key.mods.contains(VtMods::SHIFT) {
        return Some(key);
    }
    Some(match base {
        'm' => named(key, "Enter", "\r", alt),
        'i' => named(key, "Tab", "\t", alt),
        '[' => named(key, "Escape", "\u{1b}", alt),
        _ => key,
    })
}

fn named<'a>(key: VtKey<'a>, code: &'static str, text: &'static str, mods: VtMods) -> VtKey<'a> {
    VtKey {
        code,
        mods,
        text: Some(text),
        text_all_mods: Some(text),
        unshifted: None,
        ..key
    }
}

fn ascii_letter(letter: char) -> &'static str {
    const LETTERS: &str = "abcdefghijklmnopqrstuvwxyz";
    let at = usize::from(u8::try_from(letter).unwrap_or(b'a').saturating_sub(b'a'));
    LETTERS.get(at..at + 1).unwrap_or("a")
}

pub fn is_csi_u(bytes: &[u8]) -> bool {
    match bytes {
        [0x1b, b'[', params @ .., b'u'] => params
            .iter()
            .all(|b| b.is_ascii_digit() || matches!(b, b';' | b':')),
        _ => false,
    }
}

/// Fallback for legacy Ctrl chords encoded as CSI u. Keep the original bytes if this returns false.
pub fn push_xterm_chord(key: &VtKey<'_>, out: &mut Vec<u8>) -> bool {
    let Some(text) = key.text_all_mods.or(key.text).filter(|t| !t.is_empty()) else {
        return false;
    };
    if key.mods.contains(VtMods::ALT) {
        out.push(0x1b);
    }
    out.extend_from_slice(text.as_bytes());
    true
}

#[cfg(feature = "ghostty")]
pub use encoder::KeyEncoder;

#[cfg(feature = "ghostty")]
mod encoder {
    #![expect(
        unsafe_code,
        reason = "libghostty-vt key encoder; every block states its SAFETY"
    )]

    use std::ptr;

    use ned_vt_sys as ffi;

    use super::{KeyAction, VtKey, VtMods, is_csi_u, legacy_key, push_xterm_chord};
    use crate::backend::{KeyEncoding, VtError};
    use crate::ghostty::{append_with, check, ghostty_mods};
    use crate::modes::VtInputModes;

    /// W3C `code` names (winit's `KeyCode` names) and their `GhosttyKey`, sorted by name.
    const KEYS: &[(&str, ffi::GhosttyKey)] = &[
        ("AltLeft", ffi::GhosttyKey_GHOSTTY_KEY_ALT_LEFT),
        ("AltRight", ffi::GhosttyKey_GHOSTTY_KEY_ALT_RIGHT),
        ("ArrowDown", ffi::GhosttyKey_GHOSTTY_KEY_ARROW_DOWN),
        ("ArrowLeft", ffi::GhosttyKey_GHOSTTY_KEY_ARROW_LEFT),
        ("ArrowRight", ffi::GhosttyKey_GHOSTTY_KEY_ARROW_RIGHT),
        ("ArrowUp", ffi::GhosttyKey_GHOSTTY_KEY_ARROW_UP),
        ("AudioVolumeDown", ffi::GhosttyKey_GHOSTTY_KEY_AUDIO_VOLUME_DOWN),
        ("AudioVolumeMute", ffi::GhosttyKey_GHOSTTY_KEY_AUDIO_VOLUME_MUTE),
        ("AudioVolumeUp", ffi::GhosttyKey_GHOSTTY_KEY_AUDIO_VOLUME_UP),
        ("Backquote", ffi::GhosttyKey_GHOSTTY_KEY_BACKQUOTE),
        ("Backslash", ffi::GhosttyKey_GHOSTTY_KEY_BACKSLASH),
        ("Backspace", ffi::GhosttyKey_GHOSTTY_KEY_BACKSPACE),
        ("BracketLeft", ffi::GhosttyKey_GHOSTTY_KEY_BRACKET_LEFT),
        ("BracketRight", ffi::GhosttyKey_GHOSTTY_KEY_BRACKET_RIGHT),
        ("BrowserBack", ffi::GhosttyKey_GHOSTTY_KEY_BROWSER_BACK),
        ("BrowserFavorites", ffi::GhosttyKey_GHOSTTY_KEY_BROWSER_FAVORITES),
        ("BrowserForward", ffi::GhosttyKey_GHOSTTY_KEY_BROWSER_FORWARD),
        ("BrowserHome", ffi::GhosttyKey_GHOSTTY_KEY_BROWSER_HOME),
        ("BrowserRefresh", ffi::GhosttyKey_GHOSTTY_KEY_BROWSER_REFRESH),
        ("BrowserSearch", ffi::GhosttyKey_GHOSTTY_KEY_BROWSER_SEARCH),
        ("BrowserStop", ffi::GhosttyKey_GHOSTTY_KEY_BROWSER_STOP),
        ("CapsLock", ffi::GhosttyKey_GHOSTTY_KEY_CAPS_LOCK),
        ("Comma", ffi::GhosttyKey_GHOSTTY_KEY_COMMA),
        ("ContextMenu", ffi::GhosttyKey_GHOSTTY_KEY_CONTEXT_MENU),
        ("ControlLeft", ffi::GhosttyKey_GHOSTTY_KEY_CONTROL_LEFT),
        ("ControlRight", ffi::GhosttyKey_GHOSTTY_KEY_CONTROL_RIGHT),
        ("Convert", ffi::GhosttyKey_GHOSTTY_KEY_CONVERT),
        ("Copy", ffi::GhosttyKey_GHOSTTY_KEY_COPY),
        ("Cut", ffi::GhosttyKey_GHOSTTY_KEY_CUT),
        ("Delete", ffi::GhosttyKey_GHOSTTY_KEY_DELETE),
        ("Digit0", ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_0),
        ("Digit1", ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_1),
        ("Digit2", ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_2),
        ("Digit3", ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_3),
        ("Digit4", ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_4),
        ("Digit5", ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_5),
        ("Digit6", ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_6),
        ("Digit7", ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_7),
        ("Digit8", ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_8),
        ("Digit9", ffi::GhosttyKey_GHOSTTY_KEY_DIGIT_9),
        ("Eject", ffi::GhosttyKey_GHOSTTY_KEY_EJECT),
        ("End", ffi::GhosttyKey_GHOSTTY_KEY_END),
        ("Enter", ffi::GhosttyKey_GHOSTTY_KEY_ENTER),
        ("Equal", ffi::GhosttyKey_GHOSTTY_KEY_EQUAL),
        ("Escape", ffi::GhosttyKey_GHOSTTY_KEY_ESCAPE),
        ("F1", ffi::GhosttyKey_GHOSTTY_KEY_F1),
        ("F10", ffi::GhosttyKey_GHOSTTY_KEY_F10),
        ("F11", ffi::GhosttyKey_GHOSTTY_KEY_F11),
        ("F12", ffi::GhosttyKey_GHOSTTY_KEY_F12),
        ("F13", ffi::GhosttyKey_GHOSTTY_KEY_F13),
        ("F14", ffi::GhosttyKey_GHOSTTY_KEY_F14),
        ("F15", ffi::GhosttyKey_GHOSTTY_KEY_F15),
        ("F16", ffi::GhosttyKey_GHOSTTY_KEY_F16),
        ("F17", ffi::GhosttyKey_GHOSTTY_KEY_F17),
        ("F18", ffi::GhosttyKey_GHOSTTY_KEY_F18),
        ("F19", ffi::GhosttyKey_GHOSTTY_KEY_F19),
        ("F2", ffi::GhosttyKey_GHOSTTY_KEY_F2),
        ("F20", ffi::GhosttyKey_GHOSTTY_KEY_F20),
        ("F21", ffi::GhosttyKey_GHOSTTY_KEY_F21),
        ("F22", ffi::GhosttyKey_GHOSTTY_KEY_F22),
        ("F23", ffi::GhosttyKey_GHOSTTY_KEY_F23),
        ("F24", ffi::GhosttyKey_GHOSTTY_KEY_F24),
        ("F25", ffi::GhosttyKey_GHOSTTY_KEY_F25),
        ("F3", ffi::GhosttyKey_GHOSTTY_KEY_F3),
        ("F4", ffi::GhosttyKey_GHOSTTY_KEY_F4),
        ("F5", ffi::GhosttyKey_GHOSTTY_KEY_F5),
        ("F6", ffi::GhosttyKey_GHOSTTY_KEY_F6),
        ("F7", ffi::GhosttyKey_GHOSTTY_KEY_F7),
        ("F8", ffi::GhosttyKey_GHOSTTY_KEY_F8),
        ("F9", ffi::GhosttyKey_GHOSTTY_KEY_F9),
        ("Fn", ffi::GhosttyKey_GHOSTTY_KEY_FN),
        ("FnLock", ffi::GhosttyKey_GHOSTTY_KEY_FN_LOCK),
        ("Help", ffi::GhosttyKey_GHOSTTY_KEY_HELP),
        ("Home", ffi::GhosttyKey_GHOSTTY_KEY_HOME),
        ("Insert", ffi::GhosttyKey_GHOSTTY_KEY_INSERT),
        ("IntlBackslash", ffi::GhosttyKey_GHOSTTY_KEY_INTL_BACKSLASH),
        ("IntlRo", ffi::GhosttyKey_GHOSTTY_KEY_INTL_RO),
        ("IntlYen", ffi::GhosttyKey_GHOSTTY_KEY_INTL_YEN),
        ("KanaMode", ffi::GhosttyKey_GHOSTTY_KEY_KANA_MODE),
        ("KeyA", ffi::GhosttyKey_GHOSTTY_KEY_A),
        ("KeyB", ffi::GhosttyKey_GHOSTTY_KEY_B),
        ("KeyC", ffi::GhosttyKey_GHOSTTY_KEY_C),
        ("KeyD", ffi::GhosttyKey_GHOSTTY_KEY_D),
        ("KeyE", ffi::GhosttyKey_GHOSTTY_KEY_E),
        ("KeyF", ffi::GhosttyKey_GHOSTTY_KEY_F),
        ("KeyG", ffi::GhosttyKey_GHOSTTY_KEY_G),
        ("KeyH", ffi::GhosttyKey_GHOSTTY_KEY_H),
        ("KeyI", ffi::GhosttyKey_GHOSTTY_KEY_I),
        ("KeyJ", ffi::GhosttyKey_GHOSTTY_KEY_J),
        ("KeyK", ffi::GhosttyKey_GHOSTTY_KEY_K),
        ("KeyL", ffi::GhosttyKey_GHOSTTY_KEY_L),
        ("KeyM", ffi::GhosttyKey_GHOSTTY_KEY_M),
        ("KeyN", ffi::GhosttyKey_GHOSTTY_KEY_N),
        ("KeyO", ffi::GhosttyKey_GHOSTTY_KEY_O),
        ("KeyP", ffi::GhosttyKey_GHOSTTY_KEY_P),
        ("KeyQ", ffi::GhosttyKey_GHOSTTY_KEY_Q),
        ("KeyR", ffi::GhosttyKey_GHOSTTY_KEY_R),
        ("KeyS", ffi::GhosttyKey_GHOSTTY_KEY_S),
        ("KeyT", ffi::GhosttyKey_GHOSTTY_KEY_T),
        ("KeyU", ffi::GhosttyKey_GHOSTTY_KEY_U),
        ("KeyV", ffi::GhosttyKey_GHOSTTY_KEY_V),
        ("KeyW", ffi::GhosttyKey_GHOSTTY_KEY_W),
        ("KeyX", ffi::GhosttyKey_GHOSTTY_KEY_X),
        ("KeyY", ffi::GhosttyKey_GHOSTTY_KEY_Y),
        ("KeyZ", ffi::GhosttyKey_GHOSTTY_KEY_Z),
        ("LaunchApp1", ffi::GhosttyKey_GHOSTTY_KEY_LAUNCH_APP_1),
        ("LaunchApp2", ffi::GhosttyKey_GHOSTTY_KEY_LAUNCH_APP_2),
        ("LaunchMail", ffi::GhosttyKey_GHOSTTY_KEY_LAUNCH_MAIL),
        ("MediaPlayPause", ffi::GhosttyKey_GHOSTTY_KEY_MEDIA_PLAY_PAUSE),
        ("MediaSelect", ffi::GhosttyKey_GHOSTTY_KEY_MEDIA_SELECT),
        ("MediaStop", ffi::GhosttyKey_GHOSTTY_KEY_MEDIA_STOP),
        ("MediaTrackNext", ffi::GhosttyKey_GHOSTTY_KEY_MEDIA_TRACK_NEXT),
        (
            "MediaTrackPrevious",
            ffi::GhosttyKey_GHOSTTY_KEY_MEDIA_TRACK_PREVIOUS,
        ),
        ("MetaLeft", ffi::GhosttyKey_GHOSTTY_KEY_META_LEFT),
        ("MetaRight", ffi::GhosttyKey_GHOSTTY_KEY_META_RIGHT),
        ("Minus", ffi::GhosttyKey_GHOSTTY_KEY_MINUS),
        ("NonConvert", ffi::GhosttyKey_GHOSTTY_KEY_NON_CONVERT),
        ("NumLock", ffi::GhosttyKey_GHOSTTY_KEY_NUM_LOCK),
        ("Numpad0", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_0),
        ("Numpad1", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_1),
        ("Numpad2", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_2),
        ("Numpad3", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_3),
        ("Numpad4", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_4),
        ("Numpad5", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_5),
        ("Numpad6", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_6),
        ("Numpad7", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_7),
        ("Numpad8", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_8),
        ("Numpad9", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_9),
        ("NumpadAdd", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_ADD),
        ("NumpadBackspace", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_BACKSPACE),
        ("NumpadBegin", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_BEGIN),
        ("NumpadClear", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_CLEAR),
        ("NumpadClearEntry", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_CLEAR_ENTRY),
        ("NumpadComma", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_COMMA),
        ("NumpadDecimal", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_DECIMAL),
        ("NumpadDelete", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_DELETE),
        ("NumpadDivide", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_DIVIDE),
        ("NumpadDown", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_DOWN),
        ("NumpadEnd", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_END),
        ("NumpadEnter", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_ENTER),
        ("NumpadEqual", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_EQUAL),
        ("NumpadHome", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_HOME),
        ("NumpadInsert", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_INSERT),
        ("NumpadLeft", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_LEFT),
        ("NumpadMemoryAdd", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_MEMORY_ADD),
        (
            "NumpadMemoryClear",
            ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_MEMORY_CLEAR,
        ),
        (
            "NumpadMemoryRecall",
            ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_MEMORY_RECALL,
        ),
        (
            "NumpadMemoryStore",
            ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_MEMORY_STORE,
        ),
        (
            "NumpadMemorySubtract",
            ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_MEMORY_SUBTRACT,
        ),
        ("NumpadMultiply", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_MULTIPLY),
        ("NumpadPageDown", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_PAGE_DOWN),
        ("NumpadPageUp", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_PAGE_UP),
        ("NumpadParenLeft", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_PAREN_LEFT),
        ("NumpadParenRight", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_PAREN_RIGHT),
        ("NumpadRight", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_RIGHT),
        ("NumpadSeparator", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_SEPARATOR),
        ("NumpadSubtract", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_SUBTRACT),
        ("NumpadUp", ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_UP),
        ("PageDown", ffi::GhosttyKey_GHOSTTY_KEY_PAGE_DOWN),
        ("PageUp", ffi::GhosttyKey_GHOSTTY_KEY_PAGE_UP),
        ("Paste", ffi::GhosttyKey_GHOSTTY_KEY_PASTE),
        ("Pause", ffi::GhosttyKey_GHOSTTY_KEY_PAUSE),
        ("Period", ffi::GhosttyKey_GHOSTTY_KEY_PERIOD),
        ("Power", ffi::GhosttyKey_GHOSTTY_KEY_POWER),
        ("PrintScreen", ffi::GhosttyKey_GHOSTTY_KEY_PRINT_SCREEN),
        ("Quote", ffi::GhosttyKey_GHOSTTY_KEY_QUOTE),
        ("ScrollLock", ffi::GhosttyKey_GHOSTTY_KEY_SCROLL_LOCK),
        ("Semicolon", ffi::GhosttyKey_GHOSTTY_KEY_SEMICOLON),
        ("ShiftLeft", ffi::GhosttyKey_GHOSTTY_KEY_SHIFT_LEFT),
        ("ShiftRight", ffi::GhosttyKey_GHOSTTY_KEY_SHIFT_RIGHT),
        ("Slash", ffi::GhosttyKey_GHOSTTY_KEY_SLASH),
        ("Sleep", ffi::GhosttyKey_GHOSTTY_KEY_SLEEP),
        ("Space", ffi::GhosttyKey_GHOSTTY_KEY_SPACE),
        ("SuperLeft", ffi::GhosttyKey_GHOSTTY_KEY_META_LEFT),
        ("SuperRight", ffi::GhosttyKey_GHOSTTY_KEY_META_RIGHT),
        ("Tab", ffi::GhosttyKey_GHOSTTY_KEY_TAB),
        ("WakeUp", ffi::GhosttyKey_GHOSTTY_KEY_WAKE_UP),
    ];

    fn ghostty_key(code: &str) -> ffi::GhosttyKey {
        KEYS.binary_search_by(|(name, _)| (*name).cmp(code))
            .map_or(ffi::GhosttyKey_GHOSTTY_KEY_UNIDENTIFIED, |at| KEYS[at].1)
    }

    #[derive(Debug)]
    pub struct KeyEncoder {
        encoder: ffi::GhosttyKeyEncoder,
        event: ffi::GhosttyKeyEvent,
        applied: Option<VtInputModes>,
    }

    // SAFETY: the handles belong to this value alone and libghostty has no thread affinity.
    unsafe impl Send for KeyEncoder {}

    impl Drop for KeyEncoder {
        fn drop(&mut self) {
            // SAFETY: both handles are ours and freed once.
            unsafe {
                ffi::ghostty_key_event_free(self.event);
                ffi::ghostty_key_encoder_free(self.encoder);
            }
        }
    }

    impl KeyEncoding for KeyEncoder {
        fn new() -> Result<Self, VtError> {
            let mut encoder = ptr::null_mut();
            let mut event = ptr::null_mut();
            // SAFETY: out pointers to fresh handles; a null allocator selects libghostty's default.
            check(unsafe { ffi::ghostty_key_encoder_new(ptr::null(), &raw mut encoder) })?;
            // SAFETY: as above.
            if let Err(e) = check(unsafe { ffi::ghostty_key_event_new(ptr::null(), &raw mut event) }) {
                // SAFETY: the encoder was created above and is not used again.
                unsafe { ffi::ghostty_key_encoder_free(encoder) };
                return Err(e);
            }
            Ok(Self {
                encoder,
                event,
                applied: None,
            })
        }

        fn encode(
            &mut self,
            modes: &VtInputModes,
            key: &VtKey<'_>,
            out: &mut Vec<u8>,
        ) -> Result<bool, VtError> {
            let legacy = modes.legacy_keyboard();
            let key = if legacy {
                match legacy_key(key) {
                    Some(key) => key,
                    None => return Ok(false),
                }
            } else {
                *key
            };
            let text = key
                .text
                .filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
                .unwrap_or("");
            let shift_made_text = key.mods.contains(VtMods::SHIFT)
                && text != " "
                && text.chars().next().is_some_and(|c| Some(c) != key.unshifted);
            // A fast key can arrive before vi's mode change. An escape sequence
            // for the Shift already consumed by the text would leave insert mode.
            if modes.modify_other_keys_2
                && modes.kitty.is_empty()
                && !key.composing
                && key.action != KeyAction::Release
                && key.mods == VtMods::SHIFT
                && shift_made_text
            {
                out.extend_from_slice(text.as_bytes());
                return Ok(true);
            }
            self.apply(modes);
            self.describe(&key, text, shift_made_text);
            let (encoder, event) = (self.encoder, self.event);
            let start = out.len();
            let written = append_with(out, 16, |buf, len, written| {
                // SAFETY: live handles; libghostty writes at most `len` bytes to `buf`.
                unsafe { ffi::ghostty_key_encoder_encode(encoder, event, buf.cast(), len, written) }
            })?;
            if legacy && key.mods.contains(VtMods::CTRL) && is_csi_u(&out[start..]) {
                let csi_end = out.len();
                if push_xterm_chord(&key, out) {
                    out.drain(start..csi_end);
                }
            }
            Ok(written > 0)
        }
    }

    impl KeyEncoder {
        fn apply(&mut self, modes: &VtInputModes) {
            use ffi::{
                GhosttyKeyEncoderOption_GHOSTTY_KEY_ENCODER_OPT_ALT_ESC_PREFIX as ALT_ESC_PREFIX,
                GhosttyKeyEncoderOption_GHOSTTY_KEY_ENCODER_OPT_BACKARROW_KEY_MODE as BACKARROW,
                GhosttyKeyEncoderOption_GHOSTTY_KEY_ENCODER_OPT_CURSOR_KEY_APPLICATION as CURSOR_KEYS,
                GhosttyKeyEncoderOption_GHOSTTY_KEY_ENCODER_OPT_IGNORE_KEYPAD_WITH_NUMLOCK as KEYPAD_NUMLOCK,
                GhosttyKeyEncoderOption_GHOSTTY_KEY_ENCODER_OPT_KEYPAD_KEY_APPLICATION as KEYPAD_KEYS,
                GhosttyKeyEncoderOption_GHOSTTY_KEY_ENCODER_OPT_KITTY_FLAGS as KITTY,
                GhosttyKeyEncoderOption_GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT as OPTION_AS_ALT,
                GhosttyKeyEncoderOption_GHOSTTY_KEY_ENCODER_OPT_MODIFY_OTHER_KEYS_STATE_2 as MOK2,
            };
            if self.applied == Some(*modes) {
                return;
            }
            let flags = [
                (CURSOR_KEYS, modes.app_cursor),
                (KEYPAD_KEYS, modes.app_keypad),
                (KEYPAD_NUMLOCK, modes.ignore_keypad_numlock),
                (ALT_ESC_PREFIX, modes.alt_esc_prefix),
                (MOK2, modes.modify_other_keys_2),
                (BACKARROW, modes.backarrow_bs),
            ];
            let kitty: ffi::GhosttyKittyKeyFlags = modes.kitty.bits();
            // ned's Meta is Option on macOS, as Alt elsewhere.
            let option_as_alt = ffi::GhosttyOptionAsAlt_GHOSTTY_OPTION_AS_ALT_TRUE;
            // SAFETY: each option gets a pointer to a value of its documented type, read during the call.
            unsafe {
                for (option, value) in flags {
                    ffi::ghostty_key_encoder_setopt(self.encoder, option, (&raw const value).cast());
                }
                ffi::ghostty_key_encoder_setopt(self.encoder, KITTY, (&raw const kitty).cast());
                ffi::ghostty_key_encoder_setopt(
                    self.encoder,
                    OPTION_AS_ALT,
                    (&raw const option_as_alt).cast(),
                );
            }
            self.applied = Some(*modes);
        }

        /// The event borrows the text through any retry with a larger buffer.
        fn describe(&mut self, key: &VtKey<'_>, text: &str, shift_made_text: bool) {
            let action = match key.action {
                KeyAction::Press => ffi::GhosttyKeyAction_GHOSTTY_KEY_ACTION_PRESS,
                KeyAction::Repeat => ffi::GhosttyKeyAction_GHOSTTY_KEY_ACTION_REPEAT,
                KeyAction::Release => ffi::GhosttyKeyAction_GHOSTTY_KEY_ACTION_RELEASE,
            };
            let unshifted = key.unshifted.map_or(0, u32::from);
            let consumed = if shift_made_text {
                VtMods::SHIFT
            } else {
                VtMods::empty()
            };
            // SAFETY: the event is live; `text` outlives the encode call that reads it.
            unsafe {
                ffi::ghostty_key_event_set_action(self.event, action);
                ffi::ghostty_key_event_set_key(self.event, ghostty_key(key.code));
                ffi::ghostty_key_event_set_mods(self.event, ghostty_mods(key.mods));
                ffi::ghostty_key_event_set_consumed_mods(self.event, ghostty_mods(consumed));
                ffi::ghostty_key_event_set_utf8(self.event, text.as_ptr().cast(), text.len());
                ffi::ghostty_key_event_set_unshifted_codepoint(self.event, unshifted);
                ffi::ghostty_key_event_set_composing(self.event, key.composing);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_key_table_is_sorted_and_complete() {
            assert!(KEYS.windows(2).all(|w| w[0].0 < w[1].0));
            assert_eq!(ghostty_key("KeyA"), ffi::GhosttyKey_GHOSTTY_KEY_A);
            assert_eq!(
                ghostty_key("NumpadEnter"),
                ffi::GhosttyKey_GHOSTTY_KEY_NUMPAD_ENTER
            );
            assert_eq!(ghostty_key("SuperLeft"), ffi::GhosttyKey_GHOSTTY_KEY_META_LEFT);
            assert_eq!(ghostty_key("Lang9"), ffi::GhosttyKey_GHOSTTY_KEY_UNIDENTIFIED);
        }
    }
}
