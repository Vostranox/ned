// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask check-targets --vt` links this test for `x86_64-pc-windows-gnu` without running it.

#![allow(unsafe_code, reason = "the test calls the C API")]

#[test]
fn a_missing_osc_command_has_no_title() {
    use ned_vt_sys as ffi;
    let mut title: *const std::ffi::c_char = std::ptr::null();
    // SAFETY: a null command is allowed and the out slot holds a string pointer.
    assert!(!unsafe {
        ffi::ghostty_osc_command_data(
            std::ptr::null_mut(),
            ffi::GhosttyOscCommandData_GHOSTTY_OSC_DATA_CHANGE_WINDOW_TITLE_STR,
            (&raw mut title).cast(),
        )
    });
}

#[test]
fn the_key_encoder_accepts_an_omitted_length() {
    use ned_vt_sys as ffi;
    use std::ptr::{null, null_mut};
    let mut encoder = null_mut();
    let mut event = null_mut();
    let mut buf = [0; 8];
    // SAFETY: the handles are created here, used with the documented optional
    // length pointer and a buffer of the stated size, then released once.
    unsafe {
        assert_eq!(
            ffi::ghostty_key_encoder_new(null(), &raw mut encoder),
            ffi::GhosttyResult_GHOSTTY_SUCCESS
        );
        assert_eq!(
            ffi::ghostty_key_event_new(null(), &raw mut event),
            ffi::GhosttyResult_GHOSTTY_SUCCESS
        );
        ffi::ghostty_key_event_set_key(event, ffi::GhosttyKey_GHOSTTY_KEY_ENTER);
        assert_eq!(
            ffi::ghostty_key_encoder_encode(encoder, event, null_mut(), 0, null_mut()),
            ffi::GhosttyResult_GHOSTTY_OUT_OF_SPACE
        );
        assert_eq!(
            ffi::ghostty_key_encoder_encode(encoder, event, buf.as_mut_ptr(), buf.len(), null_mut()),
            ffi::GhosttyResult_GHOSTTY_SUCCESS
        );
        ffi::ghostty_key_event_free(event);
        ffi::ghostty_key_encoder_free(encoder);
    }
    assert_eq!(buf[0], 13);
}
