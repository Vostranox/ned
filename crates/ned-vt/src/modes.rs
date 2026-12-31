// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::atomic::{AtomicU64, Ordering};

bitflags::bitflags! {
    /// The kitty keyboard protocol's progressive-enhancement flags (`CSI > flags u`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct KittyFlags: u8 {
        const DISAMBIGUATE = 1;
        /// Report press, repeat and release (2).
        const REPORT_EVENTS = 1 << 1;
        const REPORT_ALTERNATES = 1 << 2;
        /// Report every key as an escape code (8).
        const REPORT_ALL = 1 << 3;
        const REPORT_ASSOCIATED = 1 << 4;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MouseTracking {
    #[default]
    Off,
    /// X10: presses only (9).
    X10,
    /// Presses and releases (1000).
    Normal,
    /// Also motion while a button is held (1002).
    Button,
    /// Every motion (1003).
    Any,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MouseFormat {
    #[default]
    X10,
    /// UTF-8 coordinates (1005).
    Utf8,
    /// SGR (1006).
    Sgr,
    /// urxvt (1015).
    Urxvt,
    /// SGR with pixel coordinates (1016).
    SgrPixels,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per terminal mode, as the program sets them"
)]
pub struct VtInputModes {
    /// DECCKM (?1): cursor keys send `ESC O x`.
    pub app_cursor: bool,
    /// DECNKM (?66): the keypad sends application sequences.
    pub app_keypad: bool,
    /// ?1035: Num Lock keypad keys stay numeric in application keypad mode.
    pub ignore_keypad_numlock: bool,
    /// ?1036: Alt prefixes the key with `ESC`.
    pub alt_esc_prefix: bool,
    /// DECBKM (?67): Backspace sends BS instead of DEL.
    pub backarrow_bs: bool,
    /// xterm modifyOtherKeys mode 2 (`CSI > 4 ; 2 m`).
    pub modify_other_keys_2: bool,
    /// Each screen has its own kitty keyboard flags.
    pub kitty: KittyFlags,
    /// ?2004 brackets pasted text.
    pub bracketed_paste: bool,
    /// ?1004 requests focus reports.
    pub focus_events: bool,
    pub mouse: MouseTracking,
    pub mouse_format: MouseFormat,
    /// ?1007: the wheel sends cursor keys on the alternate screen.
    pub alternate_scroll: bool,
    /// The alternate screen is active (?1049, ?1047, ?47).
    pub alt_screen: bool,
    /// ?2026: the program holds synchronized output.
    pub sync_output: bool,
}

impl Default for VtInputModes {
    /// The modes of a fresh terminal: libghostty's defaults.
    fn default() -> Self {
        Self {
            app_cursor: false,
            app_keypad: false,
            ignore_keypad_numlock: true,
            alt_esc_prefix: true,
            backarrow_bs: false,
            modify_other_keys_2: false,
            kitty: KittyFlags::empty(),
            bracketed_paste: false,
            focus_events: false,
            mouse: MouseTracking::Off,
            mouse_format: MouseFormat::X10,
            alternate_scroll: true,
            alt_screen: false,
            sync_output: false,
        }
    }
}

mod bit {
    pub const APP_CURSOR: u32 = 0;
    pub const APP_KEYPAD: u32 = 1;
    pub const IGNORE_KEYPAD_NUMLOCK: u32 = 2;
    pub const ALT_ESC_PREFIX: u32 = 3;
    pub const BACKARROW_BS: u32 = 4;
    pub const MODIFY_OTHER_KEYS_2: u32 = 5;
    pub const BRACKETED_PASTE: u32 = 6;
    pub const FOCUS_EVENTS: u32 = 7;
    pub const ALTERNATE_SCROLL: u32 = 8;
    pub const ALT_SCREEN: u32 = 9;
    pub const SYNC_OUTPUT: u32 = 10;
    /// Three bits of [`super::MouseTracking`].
    pub const MOUSE: u32 = 16;
    /// Three bits of [`super::MouseFormat`].
    pub const MOUSE_FORMAT: u32 = 20;
    /// Eight bits of [`super::KittyFlags`].
    pub const KITTY: u32 = 24;
}

const MOUSE_TRACKING: [MouseTracking; 5] = [
    MouseTracking::Off,
    MouseTracking::X10,
    MouseTracking::Normal,
    MouseTracking::Button,
    MouseTracking::Any,
];

const MOUSE_FORMATS: [MouseFormat; 5] = [
    MouseFormat::X10,
    MouseFormat::Utf8,
    MouseFormat::Sgr,
    MouseFormat::Urxvt,
    MouseFormat::SgrPixels,
];

impl VtInputModes {
    pub fn legacy_keyboard(&self) -> bool {
        self.kitty.is_empty() && !self.modify_other_keys_2
    }

    pub fn mouse_reporting(&self) -> bool {
        self.mouse != MouseTracking::Off
    }

    pub fn to_bits(self) -> u64 {
        let flags = [
            (bit::APP_CURSOR, self.app_cursor),
            (bit::APP_KEYPAD, self.app_keypad),
            (bit::IGNORE_KEYPAD_NUMLOCK, self.ignore_keypad_numlock),
            (bit::ALT_ESC_PREFIX, self.alt_esc_prefix),
            (bit::BACKARROW_BS, self.backarrow_bs),
            (bit::MODIFY_OTHER_KEYS_2, self.modify_other_keys_2),
            (bit::BRACKETED_PASTE, self.bracketed_paste),
            (bit::FOCUS_EVENTS, self.focus_events),
            (bit::ALTERNATE_SCROLL, self.alternate_scroll),
            (bit::ALT_SCREEN, self.alt_screen),
            (bit::SYNC_OUTPUT, self.sync_output),
        ];
        let packed = flags
            .iter()
            .fold(0, |bits, (at, on)| bits | (u64::from(*on) << at));
        packed
            | (index_of(&MOUSE_TRACKING, self.mouse) << bit::MOUSE)
            | (index_of(&MOUSE_FORMATS, self.mouse_format) << bit::MOUSE_FORMAT)
            | (u64::from(self.kitty.bits()) << bit::KITTY)
    }

    pub fn from_bits(bits: u64) -> Self {
        let on = |at: u32| bits & (1 << at) != 0;
        let field = |at: u32, width: u32| ((bits >> at) & ((1 << width) - 1)) as usize;
        Self {
            app_cursor: on(bit::APP_CURSOR),
            app_keypad: on(bit::APP_KEYPAD),
            ignore_keypad_numlock: on(bit::IGNORE_KEYPAD_NUMLOCK),
            alt_esc_prefix: on(bit::ALT_ESC_PREFIX),
            backarrow_bs: on(bit::BACKARROW_BS),
            modify_other_keys_2: on(bit::MODIFY_OTHER_KEYS_2),
            kitty: KittyFlags::from_bits_truncate(field(bit::KITTY, 8) as u8),
            bracketed_paste: on(bit::BRACKETED_PASTE),
            focus_events: on(bit::FOCUS_EVENTS),
            mouse: MOUSE_TRACKING
                .get(field(bit::MOUSE, 3))
                .copied()
                .unwrap_or_default(),
            mouse_format: MOUSE_FORMATS
                .get(field(bit::MOUSE_FORMAT, 3))
                .copied()
                .unwrap_or_default(),
            alternate_scroll: on(bit::ALTERNATE_SCROLL),
            alt_screen: on(bit::ALT_SCREEN),
            sync_output: on(bit::SYNC_OUTPUT),
        }
    }
}

fn index_of<T: PartialEq>(all: &[T], value: T) -> u64 {
    all.iter().position(|v| *v == value).unwrap_or_default() as u64
}

/// The input modes of one terminal, published by the PTY actor after each batch of output and
/// by the resize worker after a successful resize. Any thread can read them without a lock.
#[derive(Debug)]
pub struct SharedModes(AtomicU64);

impl Default for SharedModes {
    fn default() -> Self {
        Self::new(VtInputModes::default())
    }
}

impl SharedModes {
    pub fn new(modes: VtInputModes) -> Self {
        Self(AtomicU64::new(modes.to_bits()))
    }

    /// The terminal lock serializes writers, so a load suffices to detect changes.
    /// The release store makes the output that set the modes visible to readers.
    pub fn publish(&self, modes: VtInputModes) -> bool {
        let bits = modes.to_bits();
        if self.0.load(Ordering::Relaxed) == bits {
            return false;
        }
        self.0.store(bits, Ordering::Release);
        true
    }

    pub fn load(&self) -> VtInputModes {
        VtInputModes::from_bits(self.0.load(Ordering::Acquire))
    }
}
