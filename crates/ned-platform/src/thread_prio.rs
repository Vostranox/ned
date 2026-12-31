// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Linux background workers use the main thread's nice value as their base, so nested
//! workers do not accumulate priority reductions.
//! Spawn long-lived workers from a thread at base priority because undoing an inherited
//! priority reduction can require privileges.

#![allow(
    unsafe_code,
    reason = "getpriority(2) and setpriority(2) have no safe wrapper; the calls are confined here"
)]

use ned_base::Role;
use ned_base::thread::StartHook;

pub const BACKGROUND_NICE: i32 = 5;

const MAX_NICE: i32 = 19;

/// Create the hook on the main thread before starting workers to capture the base priority.
pub fn start_hook() -> StartHook {
    let base = calling_thread_nice();
    Box::new(move |role| set_calling_thread_nice(role_nice(role, base)))
}

fn role_nice(role: Role, base: i32) -> i32 {
    if role.is_background() {
        (base + BACKGROUND_NICE).min(MAX_NICE)
    } else {
        base
    }
}

#[cfg(target_os = "linux")]
fn calling_thread_nice() -> i32 {
    // Linux keeps a nice value per thread, and `who` 0 is the calling thread, for which the call cannot
    // fail; -1 is therefore a nice value, not an error.
    // SAFETY: getpriority(2) has no memory-safety preconditions.
    unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) }
}

#[cfg(target_os = "linux")]
fn set_calling_thread_nice(nice: i32) {
    // Lowering the value below the inherited one needs privilege. Without it the call fails and the
    // thread keeps the value it inherited, which is the closest it can get.
    // SAFETY: setpriority(2) has no memory-safety preconditions.
    let _ = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) };
}

#[cfg(not(target_os = "linux"))]
fn calling_thread_nice() -> i32 {
    0
}

/// Other Unix systems can apply `setpriority(2)` to the whole process.
#[cfg(not(target_os = "linux"))]
fn set_calling_thread_nice(nice: i32) {
    let _ = nice;
}
