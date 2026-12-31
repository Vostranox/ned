// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Language server integration, local code tools and the diagnostics UI.

pub mod actions;
pub mod attach;
pub mod completion;
pub mod definitions;
pub mod diagnostics_ui;
pub mod environment;
pub mod feature;
pub mod file_at_point;
pub mod format;
pub mod hover;
pub mod inactive;
mod index_cache;
pub mod inlay;
pub mod lens;
pub mod log_buffer;
mod lookup;
pub mod lua;
pub mod man;
pub mod modeline;
mod moved;
pub mod rename;
mod semantic;
pub mod servers;
pub mod symbols;
mod util;

use ned_core::registry::{RegisterError, Registrar};

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

const INSTALL_HOOKS: &[InstallHook] = &[
    attach::install,
    completion::install,
    definitions::install,
    file_at_point::install,
    man::install,
    symbols::install,
    rename::install,
    actions::install,
    format::install,
    hover::install,
    diagnostics_ui::install,
    inactive::install,
    inlay::install,
    lens::install,
    modeline::install,
    log_buffer::install,
    servers::install,
    environment::install,
    lua::install,
];

/// Rolling back the registrar's unit undoes partial registrations.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
