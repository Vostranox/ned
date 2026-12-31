// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Canonical key descriptions and US-layout test input.
//! Command chords keep Shift explicit on lowercase ASCII letters (`C-S-u`).
//! Without a command modifier, `S-a` becomes `A`.
//! Keep Backspace and Delete distinct from `DEL`, `C-?` from `DEL`, and `C-@` from `C-SPC`.
//! The keymap falls back from Backspace to `DEL` and from Delete to `<deletechar>`.

use std::fmt;
use std::sync::Arc;

use ned_base::{ErrorKind, Kinded};
use smallvec::SmallVec;

use crate::input::{KeyInput, Location, Logical, Mods, NamedKey};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FnKey {
    KpEnter,
    /// `<backtab>`: Shift+Tab.
    Backtab,
    Backspace,
    Delete,
    /// `<deletechar>`: what an unbound `<delete>` falls back to.
    DeleteChar,
    Insert,
    Home,
    End,
    /// `<prior>`: Page Up.
    Prior,
    /// `<next>`: Page Down.
    Next,
    Up,
    Down,
    Left,
    Right,
    /// `<f1>` … `<f35>`.
    F(u8),
    Menu,
    Print,
    Pause,
    Mouse1,
}

const FN_NAMES: [(FnKey, &str); 18] = [
    (FnKey::KpEnter, "kp-enter"),
    (FnKey::Backtab, "backtab"),
    (FnKey::Backspace, "backspace"),
    (FnKey::Delete, "delete"),
    (FnKey::DeleteChar, "deletechar"),
    (FnKey::Insert, "insert"),
    (FnKey::Home, "home"),
    (FnKey::End, "end"),
    (FnKey::Prior, "prior"),
    (FnKey::Next, "next"),
    (FnKey::Up, "up"),
    (FnKey::Down, "down"),
    (FnKey::Left, "left"),
    (FnKey::Right, "right"),
    (FnKey::Menu, "menu"),
    (FnKey::Print, "print"),
    (FnKey::Pause, "pause"),
    (FnKey::Mouse1, "mouse-1"),
];

impl FnKey {
    pub fn from_name(name: &str) -> Option<FnKey> {
        if let Some(digits) = name.strip_prefix('f')
            && !digits.starts_with('0')
            && digits.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = digits.parse::<u8>()
            && (1..=35).contains(&n)
        {
            return Some(FnKey::F(n));
        }
        FN_NAMES.iter().find(|(_, n)| *n == name).map(|(k, _)| *k)
    }
}

impl fmt::Display for FnKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FnKey::F(n) => write!(f, "f{n}"),
            key => {
                let name = FN_NAMES.iter().find(|(k, _)| k == key).map_or("?", |(_, n)| n);
                f.write_str(name)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeyCode {
    Char(char),
    Fn(FnKey),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    code: KeyCode,
    mods: Mods,
}

impl Key {
    pub fn new(code: KeyCode, mods: Mods) -> Key {
        match code {
            KeyCode::Char('\t') if mods.contains(Mods::SHIFT) => Key {
                code: KeyCode::Fn(FnKey::Backtab),
                mods: mods - Mods::SHIFT,
            },
            KeyCode::Char(c) => Self::char_with(c, mods),
            KeyCode::Fn(_) => Key { code, mods },
        }
    }

    pub fn char(c: char) -> Key {
        Self::new(KeyCode::Char(c), Mods::empty())
    }

    pub fn fn_key(k: FnKey) -> Key {
        Self::new(KeyCode::Fn(k), Mods::empty())
    }

    pub fn code(&self) -> KeyCode {
        self.code
    }

    pub fn mods(&self) -> Mods {
        self.mods
    }

    pub fn is_printable(&self) -> bool {
        matches!(self.code, KeyCode::Char(c) if !c.is_control()) && !self.mods.has_command()
    }

    pub fn is_shifted_space(&self) -> bool {
        self.code == KeyCode::Char(' ') && self.mods == Mods::SHIFT
    }

    fn char_with(c: char, mods: Mods) -> Key {
        let (mut c, mut mods) = match c {
            // The four named control characters keep their names (`RET TAB ESC DEL`) …
            '\r' | '\t' | '\x1b' | '\x7f' => (c, mods),
            // … every other one is its Control chord: `\n` is `C-j`, NUL is `C-@`.
            c if c.is_ascii_control() => (control_base(c), mods | Mods::CTRL),
            c => (c, mods),
        };
        if c.is_ascii_alphabetic() {
            if mods.has_command() {
                if c.is_ascii_uppercase() {
                    mods |= Mods::SHIFT;
                }
                c = c.to_ascii_lowercase();
            } else if mods.contains(Mods::SHIFT) {
                c = c.to_ascii_uppercase();
                mods -= Mods::SHIFT;
            }
        }
        Key {
            code: KeyCode::Char(c),
            mods,
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Print a shifted Meta or Super letter in upper case (`M-A`). With Control, keep `S-` (`C-S-a`).
        let upper = match self.code {
            KeyCode::Char(c) if c.is_ascii_lowercase() => {
                self.mods.contains(Mods::SHIFT) && !self.mods.contains(Mods::CTRL)
            }
            _ => false,
        };
        if self.mods.contains(Mods::CTRL) {
            f.write_str("C-")?;
        }
        if self.mods.contains(Mods::ALT) {
            f.write_str("M-")?;
        }
        if self.mods.contains(Mods::SHIFT) && !upper {
            f.write_str("S-")?;
        }
        if self.mods.contains(Mods::SUPER) {
            f.write_str("s-")?;
        }
        match self.code {
            KeyCode::Char('\r') => f.write_str("RET"),
            KeyCode::Char('\t') => f.write_str("TAB"),
            KeyCode::Char('\x1b') => f.write_str("ESC"),
            KeyCode::Char('\x7f') => f.write_str("DEL"),
            KeyCode::Char(' ') => f.write_str("SPC"),
            KeyCode::Char(c) if upper => write!(f, "{}", c.to_ascii_uppercase()),
            KeyCode::Char(c) => write!(f, "{c}"),
            KeyCode::Fn(k) => write!(f, "<{k}>"),
        }
    }
}

fn control_base(c: char) -> char {
    char::from(c as u8 + 0x40).to_ascii_lowercase()
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeySeq {
    Keys(SmallVec<[Key; 4]>),
    /// `<remap> <command>`: a binding that replaces the command with this name.
    Remap(Arc<str>),
}

impl KeySeq {
    pub fn keys(&self) -> &[Key] {
        match self {
            KeySeq::Keys(keys) => keys,
            KeySeq::Remap(_) => &[],
        }
    }

    pub fn remap(&self) -> Option<&str> {
        match self {
            KeySeq::Keys(_) => None,
            KeySeq::Remap(command) => Some(command),
        }
    }
}

impl fmt::Display for KeySeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeySeq::Remap(command) => write!(f, "<remap> <{command}>"),
            KeySeq::Keys(keys) => {
                for (i, key) in keys.iter().enumerate() {
                    if i > 0 {
                        f.write_str(" ")?;
                    }
                    write!(f, "{key}")?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum KeyParseError {
    #[error("empty key sequence")]
    Empty,
    #[error("unknown key <{0}>")]
    UnknownName(String),
    #[error("unsupported modifier in `{0}`")]
    UnsupportedModifier(String),
    #[error("a modifier must prefix a single key, not `{0}`")]
    ModifiedWord(String),
    #[error("`<remap>` takes exactly one `<command>`, in `{0}`")]
    BadRemap(String),
}

impl Kinded for KeyParseError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

/// Plain words expand to sequences (`foo` is `f o o`). Bind the symbol (`!`),
/// since the key that types it depends on the layout.
pub fn parse_keys(s: &str) -> Result<KeySeq, KeyParseError> {
    let words: Vec<&str> = s.split_whitespace().collect();
    match words.as_slice() {
        [] => Err(KeyParseError::Empty),
        ["<remap>", rest @ ..] => match rest {
            [command] if is_angle(command) => Ok(KeySeq::Remap(Arc::from(&command[1..command.len() - 1]))),
            _ => Err(KeyParseError::BadRemap(s.to_owned())),
        },
        words => {
            let mut keys = SmallVec::new();
            for word in words {
                parse_word(word, &mut keys)?;
            }
            Ok(KeySeq::Keys(keys))
        }
    }
}

fn is_angle(word: &str) -> bool {
    word.len() > 2 && word.starts_with('<') && word.ends_with('>')
}

/// Leave a character after each prefix so `C--` means Control and `-`.
fn strip_mods(word: &str) -> Result<(Mods, &str), KeyParseError> {
    let mut mods = Mods::empty();
    let mut rest = word;
    while rest.len() > 2 && rest.as_bytes()[1] == b'-' {
        mods |= match rest.as_bytes()[0] {
            b'C' => Mods::CTRL,
            b'M' => Mods::ALT,
            b'S' => Mods::SHIFT,
            b's' => Mods::SUPER,
            b'A' | b'H' => return Err(KeyParseError::UnsupportedModifier(word.to_owned())),
            _ => break,
        };
        rest = &rest[2..];
    }
    Ok((mods, rest))
}

fn split_key_word(word: &str) -> Result<(Mods, &str, bool), KeyParseError> {
    let (mods, rest) = strip_mods(word)?;
    if is_angle(rest) {
        let (inner, name) = strip_mods(&rest[1..rest.len() - 1])?;
        Ok((mods | inner, name, true))
    } else {
        Ok((mods, rest, false))
    }
}

fn parse_word(word: &str, out: &mut SmallVec<[Key; 4]>) -> Result<(), KeyParseError> {
    let (mods, rest, bracketed) = split_key_word(word)?;
    if bracketed {
        let key = FnKey::from_name(rest).ok_or_else(|| KeyParseError::UnknownName(rest.to_owned()))?;
        out.push(Key::new(KeyCode::Fn(key), mods));
        return Ok(());
    }
    let named = match rest {
        "RET" => Some('\r'),
        "SPC" => Some(' '),
        "TAB" => Some('\t'),
        "ESC" => Some('\x1b'),
        "DEL" => Some('\x7f'),
        "LFD" => Some('\n'),
        "NUL" => Some('\0'),
        _ => None,
    };
    if let Some(c) = named {
        out.push(Key::new(KeyCode::Char(c), mods));
        return Ok(());
    }
    let mut chars = rest.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => out.push(Key::new(KeyCode::Char(c), mods)),
        _ if !mods.is_empty() => return Err(KeyParseError::ModifiedWord(word.to_owned())),
        _ => out.extend(rest.chars().map(Key::char)),
    }
    Ok(())
}

/// The US-QWERTY keys: W3C code, unshifted and shifted character.
const US_KEYS: [(&str, char, char); 47] = [
    ("KeyA", 'a', 'A'),
    ("KeyB", 'b', 'B'),
    ("KeyC", 'c', 'C'),
    ("KeyD", 'd', 'D'),
    ("KeyE", 'e', 'E'),
    ("KeyF", 'f', 'F'),
    ("KeyG", 'g', 'G'),
    ("KeyH", 'h', 'H'),
    ("KeyI", 'i', 'I'),
    ("KeyJ", 'j', 'J'),
    ("KeyK", 'k', 'K'),
    ("KeyL", 'l', 'L'),
    ("KeyM", 'm', 'M'),
    ("KeyN", 'n', 'N'),
    ("KeyO", 'o', 'O'),
    ("KeyP", 'p', 'P'),
    ("KeyQ", 'q', 'Q'),
    ("KeyR", 'r', 'R'),
    ("KeyS", 's', 'S'),
    ("KeyT", 't', 'T'),
    ("KeyU", 'u', 'U'),
    ("KeyV", 'v', 'V'),
    ("KeyW", 'w', 'W'),
    ("KeyX", 'x', 'X'),
    ("KeyY", 'y', 'Y'),
    ("KeyZ", 'z', 'Z'),
    ("Digit1", '1', '!'),
    ("Digit2", '2', '@'),
    ("Digit3", '3', '#'),
    ("Digit4", '4', '$'),
    ("Digit5", '5', '%'),
    ("Digit6", '6', '^'),
    ("Digit7", '7', '&'),
    ("Digit8", '8', '*'),
    ("Digit9", '9', '('),
    ("Digit0", '0', ')'),
    ("Backquote", '`', '~'),
    ("Minus", '-', '_'),
    ("Equal", '=', '+'),
    ("BracketLeft", '[', '{'),
    ("BracketRight", ']', '}'),
    ("Backslash", '\\', '|'),
    ("Semicolon", ';', ':'),
    ("Quote", '\'', '"'),
    ("Comma", ',', '<'),
    ("Period", '.', '>'),
    ("Slash", '/', '?'),
];

pub(crate) fn us_char(code: &str, shift: bool) -> Option<char> {
    US_KEYS
        .iter()
        .find(|(c, _, _)| *c == code)
        .map(|&(_, base, shifted)| if shift { shifted } else { base })
}

/// The US-QWERTY key producing `c`: its code, its unshifted character, and whether Shift is needed.
fn us_key_of(c: char) -> Option<(&'static str, char, bool)> {
    US_KEYS.iter().find_map(|&(code, base, shifted)| {
        if c == base {
            Some((code, base, false))
        } else if c == shifted {
            Some((code, base, true))
        } else {
            None
        }
    })
}

/// libxkbcommon's `XkbToControl`: the Control transform behind `text_with_all_modifiers()`.
fn xkb_to_control(c: char) -> char {
    let Ok(b) = u8::try_from(c) else {
        return c;
    };
    let out = match b {
        b'@'..=0x7e | b' ' => b & 0x1f,
        b'2' => 0,
        b'3'..=b'7' => b - (b'3' - 0x1b),
        b'8' => 0x7f,
        b'/' => b'_' & 0x1f,
        _ => b,
    };
    char::from(out)
}

impl KeyInput {
    /// Keyboard macros replay IME commits and composed text without a physical key.
    pub fn text_only(text: &str) -> KeyInput {
        KeyInput {
            code: Box::from("Unidentified"),
            logical: Logical::Unidentified,
            text: Some(Box::from(text)),
            text_all_mods: Some(Box::from(text)),
            unmodified: Logical::Unidentified,
            location: Location::Standard,
            mods: Mods::empty(),
            pressed: true,
            repeat: false,
            press: Default::default(),
        }
    }

    pub fn is_text_only(&self) -> bool {
        self.pressed
            && self.text.is_some()
            && &*self.code == "Unidentified"
            && self.logical == Logical::Unidentified
            && self.mods.is_empty()
    }

    /// Simulates US-layout presses. Also accepts `<kp-0>` … `<kp-9>` with Num Lock on.
    /// On keypad 1, winit strips Num Lock and reports `End` as the unmodified key. We keep `1`.
    /// Panics on descriptions rejected by [`KeyInput::try_spec`].
    pub fn spec(keys: &str) -> Vec<KeyInput> {
        Self::try_spec(keys).unwrap_or_else(|e| panic!("bad key spec `{keys}`: {e}"))
    }

    pub fn try_spec(keys: &str) -> Result<Vec<KeyInput>, KeyParseError> {
        let mut out = Vec::new();
        for word in keys.split_whitespace() {
            let (mods, rest, bracketed) = split_key_word(word)?;
            if bracketed {
                out.push(named_spec(rest, mods).ok_or_else(|| KeyParseError::UnknownName(rest.to_owned()))?);
                continue;
            }
            let named = match rest {
                "RET" => Some(("Enter", NamedKey::Enter)),
                "TAB" => Some(("Tab", NamedKey::Tab)),
                "DEL" => Some(("Backspace", NamedKey::Backspace)),
                "ESC" => Some(("Escape", NamedKey::Escape)),
                "SPC" => Some(("Space", NamedKey::Space)),
                _ => None,
            };
            if let Some((code, key)) = named {
                out.push(named_key(code, key, mods, Location::Standard));
                continue;
            }
            let control = match rest {
                "LFD" => Some('j'),
                "NUL" => Some('@'),
                _ => None,
            };
            if let Some(c) = control {
                out.push(char_key(c, mods | Mods::CTRL)?);
                continue;
            }
            let mut chars = rest.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => out.push(char_key(c, mods)?),
                _ if !mods.is_empty() => return Err(KeyParseError::ModifiedWord(word.to_owned())),
                _ => {
                    for c in rest.chars() {
                        out.push(char_key(c, Mods::empty())?);
                    }
                }
            }
        }
        if out.is_empty() {
            return Err(KeyParseError::Empty);
        }
        Ok(out)
    }

    pub fn released(&self) -> KeyInput {
        KeyInput {
            pressed: false,
            repeat: false,
            text: None,
            text_all_mods: None,
            ..self.clone()
        }
    }
}

fn named_spec(name: &str, mut mods: Mods) -> Option<KeyInput> {
    if let Some(digit) = name
        .strip_prefix("kp-")
        .filter(|d| d.len() == 1 && d.as_bytes()[0].is_ascii_digit())
    {
        let text: Box<str> = digit.into();
        return Some(KeyInput {
            code: format!("Numpad{digit}").into(),
            logical: Logical::Char(text.clone()),
            text: Some(text.clone()),
            text_all_mods: Some(text.clone()),
            unmodified: Logical::Char(text),
            location: Location::Numpad,
            mods,
            pressed: true,
            repeat: false,
            press: Default::default(),
        });
    }
    let (code, key, location): (String, NamedKey, Location) = match FnKey::from_name(name)? {
        FnKey::KpEnter => ("NumpadEnter".into(), NamedKey::Enter, Location::Numpad),
        FnKey::Backtab => {
            mods |= Mods::SHIFT;
            ("Tab".into(), NamedKey::Tab, Location::Standard)
        }
        FnKey::Backspace => ("Backspace".into(), NamedKey::Backspace, Location::Standard),
        FnKey::Delete | FnKey::DeleteChar => ("Delete".into(), NamedKey::Delete, Location::Standard),
        FnKey::Insert => ("Insert".into(), NamedKey::Insert, Location::Standard),
        FnKey::Home => ("Home".into(), NamedKey::Home, Location::Standard),
        FnKey::End => ("End".into(), NamedKey::End, Location::Standard),
        FnKey::Prior => ("PageUp".into(), NamedKey::PageUp, Location::Standard),
        FnKey::Next => ("PageDown".into(), NamedKey::PageDown, Location::Standard),
        FnKey::Up => ("ArrowUp".into(), NamedKey::ArrowUp, Location::Standard),
        FnKey::Down => ("ArrowDown".into(), NamedKey::ArrowDown, Location::Standard),
        FnKey::Left => ("ArrowLeft".into(), NamedKey::ArrowLeft, Location::Standard),
        FnKey::Right => ("ArrowRight".into(), NamedKey::ArrowRight, Location::Standard),
        FnKey::F(n) => (format!("F{n}"), NamedKey::F(n), Location::Standard),
        FnKey::Menu => ("ContextMenu".into(), NamedKey::ContextMenu, Location::Standard),
        FnKey::Print => ("PrintScreen".into(), NamedKey::PrintScreen, Location::Standard),
        FnKey::Pause => ("Pause".into(), NamedKey::Pause, Location::Standard),
        FnKey::Mouse1 => return None,
    };
    Some(named_key(&code, key, mods, location))
}

/// Follow xkb here. Shift+Tab has no text, Delete yields DEL and Control+Space yields NUL.
fn named_key(code: &str, key: NamedKey, mods: Mods, location: Location) -> KeyInput {
    let text = match key {
        NamedKey::Tab if mods.contains(Mods::SHIFT) => None,
        NamedKey::Enter => Some("\r"),
        NamedKey::Tab => Some("\t"),
        NamedKey::Backspace => Some("\x08"),
        NamedKey::Escape => Some("\x1b"),
        NamedKey::Space => Some(" "),
        NamedKey::Delete => Some("\x7f"),
        _ => None,
    };
    let all_mods = match (text, key) {
        (Some(_), NamedKey::Space) if mods.contains(Mods::CTRL) => Some("\0"),
        (text, _) => text,
    };
    KeyInput {
        code: code.into(),
        logical: Logical::Named(key),
        text: text.map(Box::from),
        text_all_mods: all_mods.map(Box::from),
        unmodified: Logical::Named(key),
        location,
        mods,
        pressed: true,
        repeat: false,
        press: Default::default(),
    }
}

fn char_key(c: char, mut mods: Mods) -> Result<KeyInput, KeyParseError> {
    let (code, base, shifted) = us_key_of(c).ok_or_else(|| KeyParseError::UnknownName(c.to_string()))?;
    let produced = if shifted {
        mods |= Mods::SHIFT;
        c
    } else if mods.contains(Mods::SHIFT) {
        us_char(code, true).unwrap_or(c)
    } else {
        c
    };
    let text: Box<str> = produced.to_string().into();
    let all_mods: Box<str> = if mods.contains(Mods::CTRL) {
        xkb_to_control(produced).to_string().into()
    } else {
        text.clone()
    };
    Ok(KeyInput {
        code: code.into(),
        logical: Logical::Char(text.clone()),
        text: Some(text),
        text_all_mods: Some(all_mods),
        unmodified: Logical::Char(base.to_string().into()),
        location: Location::Standard,
        mods,
        pressed: true,
        repeat: false,
        press: Default::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(s: &str) -> Vec<String> {
        parse_keys(s)
            .unwrap()
            .keys()
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn descriptions_parse_and_print_canonically() {
        assert_eq!(keys("C-x C-f"), ["C-x", "C-f"]);
        assert_eq!(keys("C-m C-i C-["), ["C-m", "C-i", "C-["]);
        assert_eq!(keys("C-? C-@"), ["C-?", "C-@"]);
        assert_eq!(keys("RET TAB ESC"), ["RET", "TAB", "ESC"]);
        assert_eq!(keys("C-S-u C-U"), ["C-S-u", "C-S-u"]);
        assert_eq!(keys("M-A M-S-a"), ["M-A", "M-A"]);
        assert_eq!(keys("S-a A"), ["A", "A"]);
        assert_eq!(
            keys("S-TAB <backtab> C-S-TAB"),
            ["<backtab>", "<backtab>", "C-<backtab>"]
        );
        assert_eq!(
            keys("C-RET M-RET S-RET M-ESC"),
            ["C-RET", "M-RET", "S-RET", "M-ESC"]
        );
        assert_eq!(
            keys("C-M-/ C-- s-c M-<up> S-<up>"),
            ["C-M-/", "C--", "s-c", "M-<up>", "S-<up>"]
        );
        assert_eq!(
            keys("<f5> <f12> <prior> <next> <kp-enter>"),
            ["<f5>", "<f12>", "<prior>", "<next>", "<kp-enter>"]
        );
        assert_eq!(keys("foo SPC LFD NUL"), ["f", "o", "o", "SPC", "C-j", "C-@"]);
        assert_eq!(keys("C-x RET f"), ["C-x", "RET", "f"]);
    }

    #[test]
    fn control_m_i_and_bracket_are_chords_of_their_own() {
        let key = |s: &str| parse_keys(s).unwrap().keys()[0];
        assert_ne!(key("C-m"), key("RET"), "`C-m` is Control+M, never Return");
        assert_ne!(key("C-i"), key("TAB"));
        assert_ne!(key("C-["), key("ESC"));
        assert_eq!(key("C-m"), Key::new(KeyCode::Char('m'), Mods::CTRL));
        assert_eq!(Key::char('\r'), key("RET"));
        assert_eq!(Key::char('\t'), key("TAB"));
        assert_eq!(Key::char('\x1b'), key("ESC"));
        assert_eq!(keys("C-M-m C-S-m"), ["C-M-m", "C-S-m"]);
        for gone in [
            "<return>",
            "<tab>",
            "<escape>",
            "C-<return>",
            "<C-return>",
            "S-<tab>",
        ] {
            assert!(
                matches!(parse_keys(gone), Err(KeyParseError::UnknownName(_))),
                "{gone} is no key name"
            );
            assert!(KeyInput::try_spec(gone).is_err(), "{gone} is no key name");
        }
    }

    #[test]
    fn remaps_and_errors() {
        let remap = parse_keys("<remap> <edit.self_insert>").unwrap();
        assert_eq!(remap.remap(), Some("edit.self_insert"));
        assert!(remap.keys().is_empty());
        assert_eq!(remap.to_string(), "<remap> <edit.self_insert>");
        assert_eq!(parse_keys("  "), Err(KeyParseError::Empty));
        assert!(matches!(parse_keys("<remap>"), Err(KeyParseError::BadRemap(_))));
        assert!(matches!(parse_keys("<nope>"), Err(KeyParseError::UnknownName(_))));
        assert!(matches!(parse_keys("<f0>"), Err(KeyParseError::UnknownName(_))));
        assert!(matches!(parse_keys("<f05>"), Err(KeyParseError::UnknownName(_))));
        assert!(matches!(
            parse_keys("H-x"),
            Err(KeyParseError::UnsupportedModifier(_))
        ));
        assert!(matches!(parse_keys("C-foo"), Err(KeyParseError::ModifiedWord(_))));
    }
}
