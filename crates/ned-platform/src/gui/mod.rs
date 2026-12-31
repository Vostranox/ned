// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The GUI half of the platform supplies what `ned-render` and `ned-ui` need from the OS behind winit,
//! so the UI crates never name an OS. The event loop runs on the main thread by default.

pub mod blur;
pub mod clipboard;
pub mod display;
#[cfg(any(windows, test))]
mod ime;
pub mod keeper;
pub mod keys;
pub mod layers;
pub mod lifecycle;
#[cfg(target_os = "macos")]
mod macos;
pub mod menu;
pub mod presentation;
pub mod quick;
pub mod surface;
pub mod title_bar;
pub mod tray;
pub mod window;
#[cfg(windows)]
mod windows;

use std::fs::File;
use std::path::Path;

use crate::fs::ops;

/// Windows GUI programs start without a console. Attach for headless runs while
/// preserving redirected handles. Windows tied to the console close with it.
pub fn attach_console() {
    #[cfg(windows)]
    windows::attach_console(false);
}

/// Attach only for a waiting client or inherited console handles. A window launched
/// independently should survive later interrupts and console closure.
/// Before attaching, Windows reports both console handles and the null device as character devices.
pub fn attach_handing_console() {
    #[cfg(windows)]
    windows::attach_console(true);
}

pub const LOG: &str = "ned-editor.log";

/// Windows GUI launches from Explorer can lack stderr. The null device counts as a destination.
#[must_use]
pub fn stderr_leads_somewhere() -> bool {
    #[cfg(windows)]
    return windows::stderr_leads_somewhere();
    #[cfg(not(windows))]
    true
}

#[must_use]
pub fn log_file(state: &Path) -> Option<File> {
    if stderr_leads_somewhere() {
        return None;
    }
    ops::open_log(&state.join(LOG)).ok()
}

/// Without stderr on Windows, this blocks until the user dismisses the message box.
pub fn say_failure(program: &str, why: &str) {
    attach_console();
    if stderr_leads_somewhere() {
        eprintln!("{program}: {why}");
        return;
    }
    tracing::error!("{why}");
    #[cfg(windows)]
    windows::message_box(program, why);
}
