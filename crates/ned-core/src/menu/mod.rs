// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A menu keeps its arguments. Command suffixes can read them with `last_args`, and callbacks
//! receive them as a list. Saved values and history live in `menus.json`.

pub mod edit;
pub mod engine;
pub mod history;
mod layout;
pub(crate) mod navigate;
pub mod settings;
pub mod spec;
pub mod where_is;

pub use self::engine::{
    Arrangement, CommandPreview, OpenMenu, Pressed, Reading, args, begin_read, close, close_all, define,
    define_preview, finish_read, last_args, open, press, preview_key, quietly, start, top,
};
pub use self::navigate::{Focus, focus, refocus};
pub use self::spec::{
    DEFAULT_DETAIL, Group, MAX_DETAIL, MenuOption, MenuSpec, OptionKind, Suffix, SuffixAction, Switch,
};
use crate::registry::{RegisterError, Registrar};

/// The engine and navigation modules register the menu commands.
pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
