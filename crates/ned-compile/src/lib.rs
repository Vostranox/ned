// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compilation and grep share an output pipeline. Workers parse the output off the core
//! and the core applies it to buffers in bounded batches.

pub mod buffer;
pub mod checkers;
pub mod feature;
pub mod grep;
pub mod header;
pub mod input;
pub mod lua;
pub mod nav;
pub mod prompt;
pub mod request;
pub mod rich;
pub mod run;
pub mod session;
pub mod worker;

use ned_core::registry::{RegisterError, Registrar};

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

const INSTALL_HOOKS: &[InstallHook] = &[
    request::install,
    buffer::install,
    run::install,
    worker::install,
    nav::install,
    prompt::install,
    input::install,
    rich::install,
    checkers::install,
    lua::install,
    session::install,
    grep::install,
    grep::export::install,
    grep::edit::install,
];

/// The registrar records definitions under the unit for rollback.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
