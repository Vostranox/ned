// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `error.data.kind` uses the same names as Lua's `err.kind`.

use ned_base::ErrorKind;

pub fn kinds() -> impl Iterator<Item = &'static str> {
    ErrorKind::ALL.into_iter().map(ErrorKind::as_str)
}

/// The thin client's exit codes.
pub mod exit {
    pub const OK: i32 = 0;
    /// Includes a cancelled `ned-edit` session.
    pub const FAILED: i32 = 1;
    pub const USAGE: i32 = 2;
    pub const NO_INSTANCE: i32 = 3;
}
