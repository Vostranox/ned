// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The main thread handles input and draws the latest snapshot without waiting for the core.

pub mod anim;
pub mod app;
pub mod bypass;
pub mod clipboard;
pub mod early_cache;
pub mod fonts;
pub mod ime;
mod input;
pub mod link;
mod overlay;
mod quick;
pub mod rescue;
mod stall;
pub mod startup;
pub mod stats;
pub mod terminals;
#[cfg(test)]
mod test_support;
mod tray;
mod window;

pub use app::{CoreLinks, Ui, UiError, UiHandle, UiInit, UiOptions};
#[cfg(feature = "test-hooks")]
pub use app::{QuickReport, WindowReport};
pub use fonts::FontChange;
pub use startup::{EarlyConfig, FIRST_FRAME_DEADLINE, FontSourceChoice};
pub use stats::UiStats;
pub use window::RAISE_WAIT;

/// On Windows the compositor does not report mapping, so first present ends the benchmark.
#[cfg(feature = "test-hooks")]
static WINDOW_SHOWN: std::sync::OnceLock<fn(Option<u32>)> = std::sync::OnceLock::new();

/// Runs on first present for each window with its monitor rate in millihertz. First hook wins.
#[cfg(feature = "test-hooks")]
pub fn on_window_shown(hook: fn(Option<u32>)) {
    let _ = WINDOW_SHOWN.set(hook);
}
