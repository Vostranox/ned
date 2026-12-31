// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The process shares one watch hub. It polls visible directories when native watches
//! are unavailable or over budget. Lost events require a rescan.

mod debounce;
mod engine;
pub mod hub;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "macos", test))]
mod macos;
mod poll;
pub mod sub;
mod tree;
#[cfg(not(any(target_os = "macos", windows)))]
mod unwatched;
#[cfg(any(windows, test))]
mod windows;

pub use debounce::MAX_CHANGES;
pub use engine::{DEFAULT_MAX_WATCHES, WatchStats};
pub use hub::WatchHub;
pub use poll::POLL_INTERVAL;
pub use sub::{ChangeKind, Depth, FsBatch, FsChange, FsSink, IgnoreFiles, PathFilter, WatchSpec, WatchSub};
