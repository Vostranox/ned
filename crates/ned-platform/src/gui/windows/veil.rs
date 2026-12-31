// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! winit shows the restored size before maximizing and has no background brush.
//! Keep the window cloaked until the first present or timeout to avoid a white flash.
//! The class brush covers unpainted areas on timeout and resize.

use std::sync::Mutex;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{GetLastError, HWND, SetLastError};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, HBRUSH};
use windows_sys::Win32::UI::WindowsAndMessaging::{GCLP_HBRBACKGROUND, SetClassLongPtrW};
use winit::window::Window;

pub(super) fn hwnd(window: &Window) -> Option<HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as HWND),
        _ => None,
    }
}

pub(crate) fn cloak(window: &Window, on: bool) -> bool {
    let Some(hwnd) = hwnd(window) else {
        return false;
    };
    let value = i32::from(on);
    // SAFETY: a live window; a 4-byte BOOL read by the call.
    let hr = unsafe { DwmSetWindowAttribute(hwnd, DWMWA_CLOAK as u32, (&raw const value).cast(), 4) };
    hr >= 0
}

/// All windows of the class share this brush.
static BRUSH: Mutex<Option<(u32, usize)>> = Mutex::new(None);

pub(crate) fn paint_background(window: &Window, (r, g, b): (u8, u8, u8)) {
    let Some(hwnd) = hwnd(window) else {
        return;
    };
    install_brush(hwnd, (r, g, b));
}

fn install_brush(hwnd: HWND, (r, g, b): (u8, u8, u8)) {
    let color = u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16;
    let mut brush = BRUSH.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if brush.is_some_and(|(c, _)| c == color) {
        return;
    }
    // SAFETY: no preconditions; a null brush is checked.
    let new: HBRUSH = unsafe { CreateSolidBrush(color) };
    if new.is_null() {
        return;
    }
    // SAFETY: a live window of the class; the brush stays alive while it is the class's.
    unsafe {
        SetLastError(0);
        if SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, new as isize) == 0 && GetLastError() != 0 {
            DeleteObject(new);
            return;
        }
    }
    if let Some((_, old)) = brush.replace((color, new as usize)) {
        // SAFETY: ned's own brush, no longer the class's.
        unsafe { DeleteObject(old as HBRUSH) };
    }
}
