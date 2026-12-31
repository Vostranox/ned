// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Terminal buffers and shell integration.

pub mod api;
pub mod async_shell;
pub mod bypass;
mod carry;
pub mod copy;
mod copy_model;
mod editor_dir;
pub mod env;
pub mod external;
pub mod feature;
pub mod lifecycle;
pub mod line;
pub mod links;
pub mod lua;
pub mod manager;
pub mod mouse;
pub mod osc133;
pub mod placement;
pub mod prefix;
pub mod profiles;
pub mod pty_handler;
pub mod record;
#[cfg(test)]
#[cfg(feature = "ghostty")]
mod redraw_tests;
pub mod remote;
pub mod route;
pub mod scrollback;
pub mod session;
pub mod shell_integration;
mod span;
pub mod state;
pub mod text;

use ned_base::SubId;
use ned_core::command::StaticPlace;
use ned_core::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, RustCallback};
use ned_core::{CommandDef, Handler};

fn command(
    reg: &mut Registrar<'_>,
    place: StaticPlace,
    name: &str,
    doc: &str,
    handler: Handler,
) -> Result<(), RegisterError> {
    reg.command(CommandDef::at(place, name, doc, handler)).map(|_| ())
}

fn on_command_post(reg: &mut Registrar<'_>, callback: RustCallback) {
    let owner = reg.unit();
    subscribe_with(
        reg,
        Subscription {
            id: SubId::default(),
            kind: EventKind::CommandPost,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(callback),
            owner,
        },
        SubOptions {
            kinds: Some(BufferKinds::all()),
            about: None,
        },
    );
}

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

const INSTALL_HOOKS: &[InstallHook] = &[
    manager::install,
    record::install,
    pty_handler::install,
    text::install,
    state::install,
    route::install,
    bypass::install,
    prefix::install,
    copy::install,
    links::install,
    osc133::install,
    mouse::install,
    placement::install,
    lifecycle::install,
    env::install,
    api::install,
    editor_dir::install,
    external::install_options,
    lua::install,
    async_shell::install,
    session::install,
    shell_integration::install,
    profiles::install,
    scrollback::install,
    line::install,
    remote::install,
];

/// The registrar rolls back earlier hooks on failure.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
