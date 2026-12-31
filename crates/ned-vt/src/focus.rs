// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![expect(
    unsafe_code,
    reason = "libghostty-vt focus encoder; every block states its SAFETY"
)]

use ned_vt_sys as ffi;

use crate::ghostty::append_with;
use crate::modes::VtInputModes;

pub fn encode_focus(modes: &VtInputModes, focused: bool, out: &mut Vec<u8>) {
    if !modes.focus_events {
        return;
    }
    let event = if focused {
        ffi::GhosttyFocusEvent_GHOSTTY_FOCUS_GAINED
    } else {
        ffi::GhosttyFocusEvent_GHOSTTY_FOCUS_LOST
    };
    let encoded = append_with(out, 3, |buf, len, written| {
        // SAFETY: libghostty writes at most `len` bytes to `buf`.
        unsafe { ffi::ghostty_focus_encode(event, buf.cast(), len, written) }
    });
    if encoded.is_err() {
        out.extend_from_slice(if focused { b"\x1b[I" } else { b"\x1b[O" });
    }
}
