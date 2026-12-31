// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use winit::window::Window;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TitleBar {
    /// The frame's background, sRGB.
    pub background: (u8, u8, u8),
    /// Its opacity, 0–1 (`frame.opacity`).
    pub alpha: f32,
}

impl TitleBar {
    /// At relative luminance 0.179 black and white text have equal contrast.
    pub fn dark(&self) -> bool {
        let linear = |c: u8| {
            let c = f32::from(c) / 255.0;
            if c <= 0.040_45 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        let (r, g, b) = self.background;
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b) < 0.179
    }

    /// The background as a Win32 `COLORREF` (`0x00BBGGRR`).
    pub fn colorref(&self) -> u32 {
        let (r, g, b) = self.background;
        u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16
    }
}

/// Reapply on the main thread after option changes and resizes. AppKit can
/// replace the frame view when decorations, zoom or full-screen state change.
pub fn apply(window: &Window, bar: &TitleBar) {
    #[cfg(target_os = "macos")]
    super::macos::title_bar(window, bar);
    #[cfg(windows)]
    {
        super::windows::caption::apply(window, bar);
        super::windows::veil::paint_background(window, bar.background);
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = (window, bar);
    fit(window);
}

fn fit(window: &Window) {
    #[cfg(target_os = "macos")]
    super::macos::fit_content(window);
    #[cfg(not(target_os = "macos"))]
    let _ = window;
}

#[cfg(feature = "test-hooks")]
pub fn content_fits(window: &Window) -> Option<bool> {
    #[cfg(target_os = "macos")]
    return super::macos::content_fits(window);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = window;
        None
    }
}
