// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![expect(
    unsafe_code,
    reason = "libghostty-vt paste encoder; every block states its SAFETY"
)]

use crate::ghostty::append_with;
use crate::modes::VtInputModes;

/// libghostty replaces ESC and ETX with spaces in both modes to prevent early termination
/// or command execution. Unbracketed pastes also turn newlines into carriage returns.
pub fn encode_paste(modes: &VtInputModes, text: &str, out: &mut Vec<u8>) {
    // libghostty rewrites unsafe bytes of its input in place, so it gets a copy.
    let mut data = text.as_bytes().to_vec();
    let bracketed = modes.bracketed_paste;
    append_paste(out, data.len(), |buf, len, written| {
        // SAFETY: `data` is a writable buffer of `data.len()` bytes; libghostty writes at most `len` bytes
        // to `buf`.
        unsafe {
            ned_vt_sys::ghostty_paste_encode(
                data.as_mut_ptr().cast(),
                data.len(),
                bracketed,
                buf.cast(),
                len,
                written,
            )
        }
    });
}

fn append_paste(
    out: &mut Vec<u8>,
    bytes: usize,
    encode: impl FnMut(*mut u8, usize, &mut usize) -> ned_vt_sys::GhosttyResult,
) {
    const BRACKET_PAIR_BYTES: usize = 12;

    // Leave the output unchanged on failure. Raw input can end a bracketed paste.
    if let Err(err) = append_with(out, bytes + BRACKET_PAIR_BYTES, encode) {
        tracing::warn!(target: "ned_vt", %err, "paste not encoded");
    }
}

#[test]
fn a_failed_paste_warns_and_leaves_previous_input_alone() {
    let mut out = b"previous".to_vec();
    let warnings = ned_platform::test_tools::logged_warnings(|| {
        append_paste(&mut out, 4, |_, _, _| {
            ned_vt_sys::GhosttyResult_GHOSTTY_INVALID_VALUE
        });
    });
    assert_eq!(out, b"previous");
    assert_eq!(warnings, ["paste not encoded"]);
}
