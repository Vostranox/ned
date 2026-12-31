// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Match the text to the caption to hide the title. DWM ignores alpha and rejects
//! caption colours before Windows 11, so leave the other attributes alone on failure.

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DwmSetWindowAttribute,
};
use winit::window::Window;

use crate::gui::title_bar::TitleBar;

fn set(hwnd: HWND, attribute: i32, value: u32) -> bool {
    // SAFETY: a live window; a 4-byte attribute read by the call.
    let hr = unsafe { DwmSetWindowAttribute(hwnd, attribute as u32, (&raw const value).cast(), 4) };
    hr >= 0
}

pub(crate) fn apply(window: &Window, bar: &TitleBar) {
    let Some(hwnd) = super::veil::hwnd(window) else {
        return;
    };
    let color = bar.colorref();
    if !set(hwnd, DWMWA_CAPTION_COLOR, color) {
        tracing::debug!(target: "ned_platform", "the DWM takes no caption colour (before Windows 11)");
        return;
    }
    set(hwnd, DWMWA_TEXT_COLOR, color);
    set(hwnd, DWMWA_BORDER_COLOR, color);
    set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, u32::from(bar.dark()));
}
