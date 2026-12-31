// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! [`spawn_named`] reports panics to the death hook and resumes unwinding so `join` sees them.
//! Threads that survive a panic use [`report_contained`] instead.
//! Linux threads inherit their creator's nice value. Start long-lived threads at base priority.

use std::io;
use std::panic;
use std::sync::OnceLock;
use std::thread::{Builder, JoinHandle};

use crate::trace::{self, PanicReport};

pub const STACK_SIZE: usize = 2 * 1024 * 1024;

/// Builds a thread with ned's stack size. Use [`spawn_named`] for the role and panic hooks.
pub fn builder() -> Builder {
    Builder::new().stack_size(STACK_SIZE)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Ui,
    Core,
    Service,
    CpuInteractive,
    /// Use for rayon and walkers too, so all background CPU work runs at the same priority.
    CpuBackground,
    Io,
    CpuSpawner,
    Spawner,
    Pty,
    Matcher,
    Clipboard,
    Glyph,
    /// The `ned-watch` watchdog and filesystem watcher.
    Watch,
    Reaper,
    /// A startup thread (`ned-gpu-init`), or `ned-font-init`, which stays for live font changes.
    Init,
}

impl Role {
    /// On Linux, nice +5 keeps background work from starving input.
    pub const fn is_background(self) -> bool {
        matches!(self, Role::CpuBackground)
    }
}

#[derive(Debug)]
pub struct ThreadDeath {
    pub name: String,
    pub role: Role,
    pub panic: PanicReport,
}

pub type StartHook = Box<dyn Fn(Role) + Send + Sync>;

pub type DeathHook = Box<dyn Fn(&ThreadDeath) + Send + Sync>;

pub type ContainedHook = Box<dyn Fn(Role, &PanicReport) + Send + Sync>;

#[derive(Default)]
pub struct ThreadHooks {
    pub on_start: Option<StartHook>,
    pub on_death: Option<DeathHook>,
    pub on_contained: Option<ContainedHook>,
}

static HOOKS: OnceLock<ThreadHooks> = OnceLock::new();

/// The first installation wins. Later callers get their hooks back.
pub fn install_hooks(hooks: ThreadHooks) -> Result<(), ThreadHooks> {
    HOOKS.set(hooks)
}

/// Apply the start hook to externally started threads such as rayon workers.
pub fn enter_role(role: Role) {
    if let Some(start) = HOOKS.get().and_then(|h| h.on_start.as_ref()) {
        start(role);
    }
}

pub fn report_contained(role: Role, panic: &PanicReport) {
    if let Some(contained) = HOOKS.get().and_then(|h| h.on_contained.as_ref()) {
        contained(role, panic);
    }
}

pub fn spawn_named(
    name: String,
    role: Role,
    f: impl FnOnce() + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    builder().name(name.clone()).spawn(move || {
        enter_role(role);
        if let Err(report) = trace::catch(f) {
            if let Some(died) = HOOKS.get().and_then(|h| h.on_death.as_ref()) {
                died(&ThreadDeath {
                    name,
                    role,
                    panic: report.clone(),
                });
            }
            panic::resume_unwind(Box::new(report))
        }
    })
}
