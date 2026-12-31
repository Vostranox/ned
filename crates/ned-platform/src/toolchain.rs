// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::OsString;
use std::sync::OnceLock;

/// The fallback names `zig` without checking for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CCompiler {
    pub program: OsString,
    /// MSVC needs its installation's `INCLUDE`, `LIB` and `PATH` alongside `cl.exe`.
    pub env: Vec<(OsString, OsString)>,
}

/// `None` means `cc` and `c++` are already executable names.
#[must_use]
pub fn default_c_compiler() -> Option<&'static CCompiler> {
    static FOUND: OnceLock<Option<CCompiler>> = OnceLock::new();
    FOUND.get_or_init(find).as_ref()
}

#[cfg(windows)]
fn find() -> Option<CCompiler> {
    let msvc = cc::windows_registry::find_tool(std::env::consts::ARCH, "cl.exe").map(|tool| CCompiler {
        program: tool.path().as_os_str().to_owned(),
        env: tool
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect(),
    });
    Some(msvc.unwrap_or_else(|| CCompiler {
        program: OsString::from("zig"),
        env: Vec::new(),
    }))
}

#[cfg(not(windows))]
fn find() -> Option<CCompiler> {
    None
}
