// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Directory listings, project trees and queued file operations.

pub mod archive;
pub mod attrs;
pub mod browse;
pub mod buffer;
pub mod compress;
pub mod edit;
pub mod feature;
pub mod find;
pub mod git;
mod gpg;
mod host_search;
pub mod index;
mod jobs;
pub mod listing;
pub mod listing_format;
pub mod look;
pub mod lua;
pub mod marks;
pub mod natural_sort;
pub mod omit;
pub mod ops;
pub mod paths;
pub mod preview;
pub mod regexp;
pub mod session;
pub mod shell;
pub mod side;
mod size;
pub mod subtree;

use ned_core::registry::{RegisterError, Registrar};

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

const INSTALL_HOOKS: &[InstallHook] = &[
    listing::install,
    listing_format::install,
    natural_sort::install,
    buffer::install,
    jobs::install,
    marks::install,
    ops::install,
    attrs::install,
    compress::install,
    regexp::install,
    omit::install,
    find::install,
    paths::install,
    edit::install,
    subtree::install,
    preview::install,
    shell::install,
    size::install,
    index::install,
    browse::install,
    lua::install,
    session::install,
    side::install,
    git::install,
    archive::install,
];

/// On error the caller can undo earlier registrations with `ned_core::unit::rollback`.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
