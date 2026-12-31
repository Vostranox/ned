// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Windows tray icon for a persistent server with no ordinary windows.

use crate::gui::menu::{MenuAction, MenuSpec};

pub const SUPPORTED: bool = cfg!(windows);

/// Install on the main thread before the event loop runs. [`show`] makes the icon visible.
pub fn install(spec: &MenuSpec, chosen: Box<dyn Fn(MenuAction)>) {
    #[cfg(windows)]
    super::windows::tray::install(spec, chosen);
    #[cfg(not(windows))]
    let _ = (spec, chosen);
}

/// Main thread only. Returns actual visibility.
pub fn show(shown: bool) -> bool {
    #[cfg(windows)]
    return super::windows::tray::show(shown);
    #[cfg(not(windows))]
    {
        let _ = shown;
        false
    }
}

pub fn shown() -> bool {
    #[cfg(windows)]
    return super::windows::tray::shown();
    #[cfg(not(windows))]
    false
}
