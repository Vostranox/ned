// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Application lifecycle events. A windowless macOS server stays off the Dock until its
//! first window. On Windows a hidden window handles logout even without editor windows.
//! A window close can prompt for unsaved work. Once the UI ends, the core must stop immediately.

use std::path::PathBuf;
use std::time::Duration;

pub use ned_display::msg::SESSION_END_LIMIT;
pub use ned_display::{LifecycleEvent, QuitSource};
use winit::event_loop::EventLoopBuilder;

/// Documents sent to a second application process before it hands off to the running editor.
/// Only a macOS app launch needs an event loop. Call on the main thread.
#[inline]
pub fn launch_files() -> Result<Vec<PathBuf>, winit::error::EventLoopError> {
    #[cfg(target_os = "macos")]
    return super::macos::launch_files();
    #[cfg(not(target_os = "macos"))]
    Ok(Vec::new())
}

pub struct Producer {
    pub sink: Box<dyn Fn(LifecycleEvent)>,
    /// Asks the core to write recovery copies before committing a logout that can still be cancelled.
    pub logout: Box<dyn Fn(Duration) -> bool>,
    /// Delay session end until recovery copies are written or the timeout expires.
    pub wait_for_core: Box<dyn Fn(Duration) -> bool>,
}

pub fn configure<T>(builder: &mut EventLoopBuilder<T>, windowless: bool) {
    #[cfg(target_os = "macos")]
    super::macos::configure(builder, windowless);
    #[cfg(not(target_os = "macos"))]
    let _ = (builder, windowless);
}

/// Starts producing the platform's lifecycle events into `producer`; call it on the main thread once the
/// event loop is built and before it runs (macOS's Open With of a launch arrives while it starts).
pub fn produce(producer: Producer) {
    #[cfg(target_os = "macos")]
    super::macos::produce(producer);
    #[cfg(windows)]
    super::windows::host::produce(producer);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = producer;
}

pub fn window_opened() {
    #[cfg(target_os = "macos")]
    super::macos::window_opened();
}

#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "macOS's delegate reads it")
)]
pub(crate) const fn four(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "macOS's delegate makes it")
)]
pub(crate) struct QuitEvent {
    pub class: u32,
    pub id: u32,
    pub reason: Option<u32>,
}

/// A quit Apple Event without a session-end reason comes from the Dock or a script.
/// Menu Quit has no quit event.
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "macOS's delegate calls it")
)]
pub(crate) fn termination(event: Option<QuitEvent>) -> LifecycleEvent {
    /// `kAELogOut`, `kAEReallyLogOut`, `kAEShowRestartDialog`, `kAEShowShutdownDialog`, `kAERestart`,
    /// `kAEShutDown`.
    const SESSION_ENDS: [&[u8; 4]; 6] = [b"logo", b"rlgo", b"rrst", b"rsdn", b"rest", b"shut"];
    let source = match event {
        Some(QuitEvent { class, id, reason }) if class == four(b"aevt") && id == four(b"quit") => {
            if reason.is_some_and(|r| SESSION_ENDS.iter().any(|code| four(code) == r)) {
                return LifecycleEvent::SessionEnding;
            }
            QuitSource::Dock
        }
        _ => QuitSource::Menu,
    };
    LifecycleEvent::QuitRequested { source }
}
