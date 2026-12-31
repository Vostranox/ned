// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The quick terminal's window and global key on macOS and Windows.

use ned_display::keys::Key;
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

pub use crate::quick::{Edge, Rect, SLIDE, SUPPORTED, UNSUPPORTED, placement, progress};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelState {
    pub panel: bool,
    pub nonactivating: bool,
    pub all_spaces: bool,
    /// It may show over a full-screen application.
    pub full_screen: bool,
    /// Windows uses AppKit's floating level (3) for topmost windows, otherwise 0.
    pub level: i64,
    pub visible: bool,
    pub key: bool,
    pub app_active: bool,
    /// Its frame, `y` downward from the primary screen's top.
    pub frame: Rect,
}

/// Main thread only. `None` unregisters the shortcut.
pub fn set_hotkey(key: Option<Key>, on_press: Box<dyn Fn()>) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    return super::macos::set_hotkey(key, on_press);
    #[cfg(windows)]
    return super::windows::quick::set_hotkey(key, on_press);
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        drop(on_press);
        match key {
            Some(_) => Err(UNSUPPORTED.to_owned()),
            None => Ok(()),
        }
    }
}

pub fn adopt(window: &Window) -> bool {
    #[cfg(target_os = "macos")]
    return super::macos::adopt(window);
    #[cfg(windows)]
    return super::windows::quick::adopt(window);
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = window;
        false
    }
}

/// Usable area of the screen under the pointer.
pub fn screen() -> Option<Rect> {
    #[cfg(target_os = "macos")]
    return super::macos::screen();
    #[cfg(windows)]
    return super::windows::quick::screen();
    #[cfg(not(any(target_os = "macos", windows)))]
    None
}

/// On macOS this affects the next window allocation. Call [`adopt`] on success
/// or [`cancel`] on failure so an unrelated window cannot become a panel.
/// Windows needs no allocation hook because `adopt` can turn any window into a tool window.
pub fn prepare(event_loop: &ActiveEventLoop) -> bool {
    #[cfg(target_os = "macos")]
    return super::macos::prepare(event_loop);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = event_loop;
        cfg!(windows)
    }
}

pub fn cancel() {
    #[cfg(target_os = "macos")]
    super::macos::cancel();
}

/// Windows clips the panel to the chosen work area on every step.
pub fn crosses_screen(shown: Rect, hidden: Rect) -> bool {
    #[cfg(target_os = "macos")]
    return super::macos::crosses_screen(shown, hidden);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (shown, hidden);
        false
    }
}

pub fn place(window: &Window, rect: Rect) {
    #[cfg(target_os = "macos")]
    super::macos::place(window, rect);
    #[cfg(windows)]
    super::windows::quick::place(window, rect);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = (window, rect);
}

pub fn show(window: &Window) {
    #[cfg(target_os = "macos")]
    super::macos::show(window);
    #[cfg(windows)]
    super::windows::quick::show(window);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = window;
}

/// Gives back the keyboard as the quick terminal starts to slide out, if it still has focus.
/// The panel stays visible for the slide.
pub fn release(window: &Window) {
    #[cfg(target_os = "macos")]
    super::macos::order_out(window, true);
    #[cfg(windows)]
    super::windows::quick::release(window);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = window;
}

/// Joining the Windows foreground input queue can cause transient focus loss.
/// Suppress autohide while the window is still in front.
pub fn holds_foreground(window: &Window) -> bool {
    #[cfg(windows)]
    return super::windows::quick::holds_foreground(window);
    #[cfg(not(windows))]
    {
        let _ = window;
        false
    }
}

/// Orders `window` out and returns focus if [`release`] hasn't run.
pub fn hide(window: &Window) {
    #[cfg(target_os = "macos")]
    super::macos::order_out(window, false);
    #[cfg(windows)]
    super::windows::quick::hide(window);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = window;
}

pub fn reduce_motion() -> bool {
    #[cfg(target_os = "macos")]
    return super::macos::reduce_motion();
    #[cfg(windows)]
    return super::windows::quick::reduce_motion();
    #[cfg(not(any(target_os = "macos", windows)))]
    false
}

pub fn inspect(window: &Window) -> Option<PanelState> {
    #[cfg(target_os = "macos")]
    return super::macos::inspect(window);
    #[cfg(windows)]
    return super::windows::quick::inspect(window);
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = window;
        None
    }
}

/// Send the Carbon event directly because typing the key requires Accessibility permission.
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub fn press_hotkey_for_test() -> bool {
    super::macos::press_for_test()
}

/// The physical key in a global shortcut. Both platforms' codes name positions on the ANSI (US)
/// layout. A shifted symbol uses its unshifted key with Shift, as for `~` on the grave accent key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Physical {
    /// `a` to `z`, as 0 to 25.
    Letter(u8),
    Digit(u8),
    /// One of [`SYMBOLS`], by its index.
    Symbol(usize),
    Space,
    Return,
    Tab,
    Escape,
    Backspace,
    /// One-based, so F1 is `F(1)`.
    F(u8),
    Delete,
    Insert,
    Home,
    End,
    Prior,
    Next,
    Left,
    Right,
    Up,
    Down,
    KpEnter,
}

const SYMBOLS: [(char, char); 11] = [
    ('`', '~'),
    ('-', '_'),
    ('=', '+'),
    ('[', '{'),
    (']', '}'),
    ('\\', '|'),
    (';', ':'),
    ('\'', '"'),
    (',', '<'),
    ('.', '>'),
    ('/', '?'),
];

/// The modifiers of a global key: (super, shift, alt, ctrl).
type Held = (bool, bool, bool, bool);

fn physical(key: &Key) -> Option<(Physical, Held)> {
    use ned_display::Mods;
    use ned_display::keys::{FnKey, KeyCode};
    const SHIFTED_DIGITS: [char; 10] = [')', '!', '@', '#', '$', '%', '^', '&', '*', '('];
    let mods = key.mods();
    let mut shift = mods.contains(Mods::SHIFT);
    let physical = match key.code() {
        KeyCode::Char(c) if c.is_ascii_lowercase() => Physical::Letter(c as u8 - b'a'),
        KeyCode::Char(c) if c.is_ascii_uppercase() => {
            shift = true;
            Physical::Letter(c as u8 - b'A')
        }
        KeyCode::Char(c) if c.is_ascii_digit() => Physical::Digit(c as u8 - b'0'),
        KeyCode::Char(' ') => Physical::Space,
        KeyCode::Char('\r') => Physical::Return,
        KeyCode::Char('\t') => Physical::Tab,
        KeyCode::Char('\x1b') => Physical::Escape,
        KeyCode::Char('\x7f') => Physical::Backspace,
        KeyCode::Char(c) => {
            if let Some(digit) = SHIFTED_DIGITS.iter().position(|d| *d == c) {
                shift = true;
                Physical::Digit(u8::try_from(digit).ok()?)
            } else {
                let index = SYMBOLS.iter().position(|(plain, up)| *plain == c || *up == c)?;
                shift |= SYMBOLS[index].0 != c;
                Physical::Symbol(index)
            }
        }
        KeyCode::Fn(fkey) => match fkey {
            FnKey::F(n) => Physical::F(n),
            FnKey::Backspace => Physical::Backspace,
            FnKey::Delete | FnKey::DeleteChar => Physical::Delete,
            FnKey::Insert => Physical::Insert,
            FnKey::Home => Physical::Home,
            FnKey::End => Physical::End,
            FnKey::Prior => Physical::Prior,
            FnKey::Next => Physical::Next,
            FnKey::Left => Physical::Left,
            FnKey::Right => Physical::Right,
            FnKey::Down => Physical::Down,
            FnKey::Up => Physical::Up,
            FnKey::KpEnter => Physical::KpEnter,
            FnKey::Backtab => {
                shift = true;
                Physical::Tab
            }
            FnKey::Menu | FnKey::Print | FnKey::Pause | FnKey::Mouse1 => return None,
        },
    };
    let held = (
        mods.contains(Mods::SUPER),
        shift,
        mods.contains(Mods::ALT),
        mods.contains(Mods::CTRL),
    );
    Some((physical, held))
}

fn mask((sup, shift, alt, ctrl): Held, bits: [u32; 4]) -> u32 {
    [sup, shift, alt, ctrl]
        .into_iter()
        .zip(bits)
        .filter(|(held, _)| *held)
        .fold(0, |mask, (_, bit)| mask | bit)
}

/// Carbon `kVK_*` codes with `cmdKey`, `shiftKey`, `optionKey`, `controlKey` bits.
#[cfg_attr(
    not(target_os = "macos"),
    allow(
        dead_code,
        reason = "macOS's hotkey reads it; the table is checked everywhere"
    )
)]
pub(crate) fn carbon_code(key: &Key) -> Option<(u32, u32)> {
    const LETTERS: [u32; 26] = [
        0x00, 0x0B, 0x08, 0x02, 0x0E, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2E, 0x2D, 0x1F, 0x23, 0x0C,
        0x0F, 0x01, 0x11, 0x20, 0x09, 0x0D, 0x07, 0x10, 0x06,
    ];
    const DIGITS: [u32; 10] = [0x1D, 0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19];
    const SYMBOL_CODES: [u32; 11] = [0x32, 0x1B, 0x18, 0x21, 0x1E, 0x2A, 0x29, 0x27, 0x2B, 0x2F, 0x2C];
    const F: [u32; 20] = [
        0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F, 0x69, 0x6B, 0x71, 0x6A, 0x40,
        0x4F, 0x50, 0x5A,
    ];
    let (physical, held) = physical(key)?;
    let code = match physical {
        Physical::Letter(i) => LETTERS[usize::from(i)],
        Physical::Digit(i) => DIGITS[usize::from(i)],
        Physical::Symbol(i) => SYMBOL_CODES[i],
        Physical::Space => 0x31,
        Physical::Return => 0x24,
        Physical::Tab => 0x30,
        Physical::Escape => 0x35,
        Physical::Backspace => 0x33,
        Physical::F(n) if (1..=20).contains(&n) => F[usize::from(n - 1)],
        Physical::Delete => 0x75,
        Physical::Home => 0x73,
        Physical::End => 0x77,
        Physical::Prior => 0x74,
        Physical::Next => 0x79,
        Physical::Left => 0x7B,
        Physical::Right => 0x7C,
        Physical::Down => 0x7D,
        Physical::Up => 0x7E,
        Physical::KpEnter => 0x4C,
        Physical::F(_) | Physical::Insert => return None,
    };
    Some((code, mask(held, [1 << 8, 1 << 9, 1 << 11, 1 << 12])))
}

/// US `VK_OEM_*` symbol positions with `MOD_WIN`, `MOD_SHIFT`, `MOD_ALT`, `MOD_CONTROL` bits.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "Windows' hotkey reads it; the table is checked everywhere"
    )
)]
pub(crate) fn virtual_key(key: &Key) -> Option<(u32, u32)> {
    const SYMBOL_KEYS: [u32; 11] = [0xC0, 0xBD, 0xBB, 0xDB, 0xDD, 0xDC, 0xBA, 0xDE, 0xBC, 0xBE, 0xBF];
    let (physical, held) = physical(key)?;
    let code = match physical {
        Physical::Letter(i) => 0x41 + u32::from(i),
        Physical::Digit(i) => 0x30 + u32::from(i),
        Physical::Symbol(i) => SYMBOL_KEYS[i],
        Physical::Space => 0x20,
        Physical::Return | Physical::KpEnter => 0x0D,
        Physical::Tab => 0x09,
        Physical::Escape => 0x1B,
        Physical::Backspace => 0x08,
        Physical::F(n) if (1..=24).contains(&n) => 0x6F + u32::from(n),
        Physical::F(_) => return None,
        Physical::Delete => 0x2E,
        Physical::Insert => 0x2D,
        Physical::Home => 0x24,
        Physical::End => 0x23,
        Physical::Prior => 0x21,
        Physical::Next => 0x22,
        Physical::Left => 0x25,
        Physical::Up => 0x26,
        Physical::Right => 0x27,
        Physical::Down => 0x28,
    };
    Some((code, mask(held, [0x8, 0x4, 0x1, 0x2])))
}
