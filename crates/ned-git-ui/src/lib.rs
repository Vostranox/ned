// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git UI. `INSTALL_HOOKS` lists the top-level hooks in order. Some hooks register other modules.

pub mod apply;
mod arguments;
pub mod bisect;
pub mod blame;
pub mod branch;
pub mod cherry;
pub mod clone;
pub mod commit;
pub mod diff_buffer;
pub mod diff_edit;
pub mod diff_look;
pub mod edit_keys;
pub mod extras;
pub mod feature;
pub mod git_lines;
pub mod gitignore;
pub mod graph;
pub mod gutter_ui;
mod listing;
pub mod log;
pub mod log_look;
pub mod lua;
pub mod marks;
pub mod menus;
pub mod merge;
pub mod message_mode;
pub mod modeline;
pub mod notes;
mod option_readers;
pub mod patch;
pub mod pickers;
mod point;
pub mod preview;
pub mod process_buffer;
pub mod rebase;
pub mod rebase_faces;
pub mod refs;
pub mod refs_look;
pub mod remote;
pub mod repository;
pub mod revision;
pub mod revision_look;
pub mod safety;
pub mod sections;
pub mod selection;
pub mod sequencer;
pub mod side_by_side;
pub mod split;
pub mod staging;
pub mod stash;
mod stash_cleanup;
pub mod status;
pub mod status_look;
pub mod submodule;
pub mod subtree;
pub mod suffixes;
pub mod wip;
pub mod worktree;

use futures_util::future::LocalBoxFuture;
use ned_core::command::Args;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdResult, Cx, Invocation};

pub(crate) type AsyncRun = fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>;

pub(crate) type SyncRun = fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult;

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

const INSTALL_HOOKS: &[InstallHook] = &[
    sections::install,
    diff_look::install,
    status::install,
    staging::install,
    apply::install,
    marks::install,
    selection::install,
    commit::install,
    message_mode::install,
    diff_buffer::install,
    edit_keys::install,
    diff_edit::install,
    revision::install,
    log::install,
    log_look::install,
    blame::install,
    process_buffer::install,
    menus::install,
    branch::install,
    remote::install,
    stash::install,
    rebase::install,
    merge::install,
    sequencer::install,
    safety::install,
    refs::install,
    worktree::install,
    submodule::install,
    suffixes::install,
    wip::install,
    bisect::install,
    patch::install,
    notes::install,
    subtree::install,
    cherry::install,
    gitignore::install,
    clone::install,
    extras::install,
    gutter_ui::install,
    side_by_side::install,
    pickers::install,
    lua::install,
    git_lines::install,
    preview::install,
    modeline::install,
    repository::install,
];

/// On error, `ned_core::unit::rollback` can undo the unit's partial registrations.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
