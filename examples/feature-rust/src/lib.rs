// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The `wordcount` feature counts lines, words and characters in a buffer.
//!
//! [`feature::WordcountFeature`] registers `wordcount.count` and
//! `wordcount.words_only` before `init.lua` runs. Bind the command in Lua.
//! The example counts on the core thread. For a cancellable background
//! count, see `crates/ned-edit/src/count.rs`.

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
