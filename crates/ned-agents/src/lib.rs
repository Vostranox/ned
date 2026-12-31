// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Terminal and ACP sessions and state detection, Claude IDE integration and change review.
//! Session state lives on the core thread. Workers and service tasks report changes back to it.

pub mod acp;
pub mod api;
pub mod arbiter;
pub mod claude;
pub mod composer;
pub mod context;
pub mod detect;
pub mod feature;
pub mod first_prompt;
mod git;
pub mod hub;
pub mod list;
pub mod list_buffer;
mod live;
mod live_actions;
mod live_panel;
pub use live_panel::counts as live_counts;
mod live_rows;
pub mod lua;
pub mod notify;
pub mod resume;
pub mod review;
mod send_target;
pub mod session;
pub mod worktree;

use std::rc::Rc;

use ned_base::SubId;
use ned_core::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{Callback, CmdError, Cx, Value};

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

const INSTALL_HOOKS: &[InstallHook] = &[
    session::install,
    arbiter::install,
    acp::install,
    hub::install,
    api::install,
    lua::install,
    list_buffer::install,
    live::install,
    live_panel::install,
    live_rows::install,
    notify::install,
    context::install,
    send_target::install,
    composer::install,
    resume::install,
    worktree::install,
    git::install,
    detect::install,
    detect::manifest::install,
    detect::gates::install,
    detect::regions::install,
    detect::identify::install,
    detect::hysteresis::install,
    detect::explain::install,
    detect::reply::install,
    claude::install,
    claude::ide_server::install,
    claude::mcp::install,
    claude::lockfile::install,
    claude::bundle::install,
    claude::hooks::install,
    claude::registry::install,
    review::install,
    review::proposal::install,
    review::checkpoint::install,
    review::buffer::install,
    list::install,
    first_prompt::install,
];

/// The registrar rolls back the unit if any hook fails.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}

fn subscribe_global(
    reg: &mut Registrar<'_>,
    kind: EventKind,
    buffers: BufferKinds,
    callback: fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>,
) {
    let owner = reg.unit();
    subscribe_with(
        reg,
        Subscription {
            id: SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(callback)),
            owner,
        },
        SubOptions {
            kinds: Some(buffers),
            about: None,
        },
    );
}
