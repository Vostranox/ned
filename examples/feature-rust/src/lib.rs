// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The wordcount feature: counts the buffer's lines, words and characters (the command `wordcount.count`).
//!
//! Layer L5 (features). Threads: the core thread. Main types: `WordcountFeature`.
//!
//! A feature is a crate `ned-app` links in: its [`feature::WordcountFeature`] registers the feature's
//! commands, options and keys through the call list `INSTALL_HOOKS` before `init.lua` runs, so the
//! user's configuration can rebind and set them.

pub mod count;
pub mod feature;

use ned_core::registry::{RegisterError, Registrar};

/// A module's registration hook.
type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

/// The crate's call list of module hooks, in registration order.
const INSTALL_HOOKS: &[InstallHook] = &[count::install];

/// Registers every module of the crate, in the order of the call list.
///
/// # Errors
///
/// The first error a hook returns; the registrar's unit rollback undoes the hooks that ran.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
