// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![expect(
    unsafe_code,
    reason = "libghostty-vt FFI helpers; every block states its SAFETY"
)]

use std::ffi::c_void;
use std::{ptr, slice};

use ned_vt_sys as ffi;

use crate::backend::{ColorScheme, Rgb, Screen, ScreenPoint, VtError};
use crate::keys::VtMods;

pub(crate) fn check(code: ffi::GhosttyResult) -> Result<(), VtError> {
    match code {
        ffi::GhosttyResult_GHOSTTY_SUCCESS => Ok(()),
        ffi::GhosttyResult_GHOSTTY_OUT_OF_MEMORY => Err(VtError::OutOfMemory),
        ffi::GhosttyResult_GHOSTTY_INVALID_VALUE => Err(VtError::InvalidValue),
        ffi::GhosttyResult_GHOSTTY_NO_VALUE => Err(VtError::NoValue),
        other => Err(VtError::Code(other)),
    }
}

/// `len` bytes at `data`; `None` for a null pointer with a nonzero length.
///
/// # Safety
///
/// Unless null, `data` points to `len` readable bytes that live for `'a`.
pub(crate) unsafe fn borrowed<'a>(data: *const u8, len: usize) -> Option<&'a [u8]> {
    if len == 0 {
        Some(&[])
    } else if data.is_null() {
        None
    } else {
        // SAFETY: the caller guarantees `len` readable bytes at `data` for `'a`.
        Some(unsafe { slice::from_raw_parts(data, len) })
    }
}

/// # Safety
///
/// `terminal` is live and `value` is what `option` documents as its input type.
pub(crate) unsafe fn set_option(
    terminal: ffi::GhosttyTerminal,
    option: ffi::GhosttyTerminalOption,
    value: *const c_void,
) -> Result<(), VtError> {
    // SAFETY: as the caller guarantees.
    check(unsafe { ffi::ghostty_terminal_set(terminal, option, value) })
}

/// # Safety
///
/// `terminal` is live and `T` is the output type `data` documents.
pub(crate) unsafe fn get<T: Default>(
    terminal: ffi::GhosttyTerminal,
    data: ffi::GhosttyTerminalData,
) -> Result<T, VtError> {
    let mut value = T::default();
    // SAFETY: `value` is storage of the documented output type.
    check(unsafe { ffi::ghostty_terminal_get(terminal, data, (&raw mut value).cast()) })?;
    Ok(value)
}

pub(crate) fn point(tag: ffi::GhosttyPointTag, col: u16, row: u32) -> ffi::GhosttyPoint {
    ffi::GhosttyPoint {
        tag,
        value: ffi::GhosttyPointValue {
            coordinate: ffi::GhosttyPointCoordinate { x: col, y: row },
        },
    }
}

pub(crate) fn screen(at: ScreenPoint) -> ffi::GhosttyPoint {
    point(ffi::GhosttyPointTag_GHOSTTY_POINT_TAG_SCREEN, at.col, at.row)
}

pub(crate) fn grid_ref() -> ffi::GhosttyGridRef {
    ffi::GhosttyGridRef {
        size: std::mem::size_of::<ffi::GhosttyGridRef>(),
        node: ptr::null_mut(),
        x: 0,
        y: 0,
    }
}

/// A linear selection with both endpoints inclusive.
pub(crate) fn selection(start: ffi::GhosttyGridRef, end: ffi::GhosttyGridRef) -> ffi::GhosttySelection {
    ffi::GhosttySelection {
        size: size_of::<ffi::GhosttySelection>(),
        start,
        end,
        rectangle: false,
    }
}

pub(crate) fn rgb(color: ffi::GhosttyColorRgb) -> Rgb {
    Rgb::new(color.r, color.g, color.b)
}

pub(crate) fn ghostty_rgb(color: Rgb) -> ffi::GhosttyColorRgb {
    ffi::GhosttyColorRgb {
        r: color.r,
        g: color.g,
        b: color.b,
    }
}

pub(crate) fn ghostty_screen(screen: Screen) -> ffi::GhosttyTerminalScreen {
    match screen {
        Screen::Primary => ffi::GhosttyTerminalScreen_GHOSTTY_TERMINAL_SCREEN_PRIMARY,
        Screen::Alternate => ffi::GhosttyTerminalScreen_GHOSTTY_TERMINAL_SCREEN_ALTERNATE,
    }
}

pub(crate) fn ghostty_scheme(scheme: ColorScheme) -> ffi::GhosttyColorScheme {
    match scheme {
        ColorScheme::Light => ffi::GhosttyColorScheme_GHOSTTY_COLOR_SCHEME_LIGHT,
        ColorScheme::Dark => ffi::GhosttyColorScheme_GHOSTTY_COLOR_SCHEME_DARK,
    }
}

/// libghostty's modifier bits, which `VtMods` shares.
pub(crate) fn ghostty_mods(mods: VtMods) -> ffi::GhosttyMods {
    ffi::GhosttyMods::from(mods.bits())
}

/// On `OUT_OF_SPACE`, libghostty puts the required size in `written`. The call may be retried.
pub(crate) fn append_with(
    out: &mut Vec<u8>,
    first_guess: usize,
    mut fill: impl FnMut(*mut u8, usize, &mut usize) -> ffi::GhosttyResult,
) -> Result<usize, VtError> {
    let start = out.len();
    let mut space = first_guess;
    loop {
        // A safe callback may overstate how many bytes it initialized.
        out.resize(start + space, 0);
        let mut written = 0;
        let code = fill(out[start..].as_mut_ptr(), space, &mut written);
        if code != ffi::GhosttyResult_GHOSTTY_SUCCESS || written > space {
            out.truncate(start);
            if code == ffi::GhosttyResult_GHOSTTY_OUT_OF_SPACE && written > space {
                space = written;
                continue;
            }
            check(code)?;
            return Err(VtError::InvalidValue);
        }
        out.truncate(start + written);
        return Ok(written);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_encoder_cannot_expose_stale_or_partial_output() {
        let mut out = b"abc".to_vec();
        out.truncate(1);
        assert_eq!(
            append_with(&mut out, 2, |_, _, len| {
                *len = 2;
                ffi::GhosttyResult_GHOSTTY_SUCCESS
            })
            .unwrap(),
            2
        );
        assert_eq!(out, [b'a', 0, 0]);
        assert!(append_with(&mut out, 2, |_, _, _| ffi::GhosttyResult_GHOSTTY_INVALID_VALUE).is_err());
        assert_eq!(out.len(), 3);
    }
}
