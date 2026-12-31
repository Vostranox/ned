// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The ned-api v1 server. Methods read a per-batch view or call the core thread.

pub mod lua;
pub mod methods;
pub mod schema;
pub mod server;

use ned_core::registry::{RegisterError, Registrar};

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

const INSTALL_HOOKS: &[InstallHook] = &[
    schema::install,
    lua::install,
    server::install,
    server::listener::install,
    server::conn::install,
    server::identity::install,
    server::policy::install,
    server::question::install,
    server::audit::install,
    server::ring::install,
    server::fifo::install,
    methods::install,
    methods::core::install,
    methods::file::install,
    methods::editor::install,
    methods::reach::install,
    methods::prompt::install,
    methods::askpass::install,
    methods::buffer::install,
    methods::selection::install,
    methods::diagnostics::install,
    methods::locations::install,
    methods::command::install,
    methods::notify::install,
    methods::lua::install,
    methods::shell::install,
    server::ext::install,
];

/// Roll back the registrar's unit to undo hooks that ran before an error.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
