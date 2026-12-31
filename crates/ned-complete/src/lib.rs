// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Prompt and in-buffer completion. Sessions run on the core thread.

pub mod act;
pub mod environment;
pub mod export;
pub mod git_trust;
pub mod history;
pub mod inbuffer;
pub mod input;
pub mod lua;
pub mod pickers;
pub mod pivot;
pub mod presenter;
pub mod preview;
pub mod preview_image;
pub mod session;
pub mod snippet;
pub mod source;
pub mod symbol_index;

use std::sync::{Mutex, MutexGuard, PoisonError};

use ned_core::registry::{RegisterError, Registrar};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

const INSTALL_HOOKS: &[InstallHook] = &[
    session::install,
    input::install,
    history::install,
    preview::install,
    preview_image::install,
    pivot::install,
    act::install,
    export::install,
    lua::install,
    source::install,
    source::fixed::install,
    source::process::install,
    source::inproc::install,
    source::multi::install,
    presenter::install,
    presenter::inline::install,
    presenter::list::install,
    presenter::picker::install,
    presenter::popup::install,
    presenter::ghost::install,
    pickers::install,
    pickers::files::install,
    git_trust::install,
    pickers::fd::install,
    pickers::rg::install,
    pickers::buffers::install,
    pickers::recent::install,
    pickers::mx::install,
    pickers::kill_ring::install,
    pickers::dirs::install,
    pickers::symbols::install,
    pickers::lines::install,
    pickers::zoxide::install,
    pickers::locate::install,
    pickers::tabs::install,
    pickers::encodings::install,
    pickers::projects::install,
    pickers::references::install,
    symbol_index::install,
    inbuffer::install,
    inbuffer::popup::install,
    inbuffer::providers::install,
    inbuffer::shell::install,
    inbuffer::settings::install,
    snippet::install,
    presenter::chips::install,
    pickers::help::install,
    pickers::outline::install,
    pickers::marks::install,
    pickers::process::install,
    pickers::spaces::install,
];

/// Roll back the registrar's unit to undo partial registration on failure.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
