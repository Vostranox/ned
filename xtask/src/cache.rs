// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build caches shared by every tree on the machine, so a package copy can reuse Zig
//! packages and libghostty.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

/// Tests must avoid the user's caches even under plain `cargo test`. Locate the build tree
/// from `<target>[/<triple>]/<profile>/deps/xtask-<hash>` so custom target paths work too.
#[cfg(test)]
pub fn root() -> PathBuf {
    let exe = env::current_exe().unwrap_or_default();
    let tree = exe
        .ancestors()
        .nth(3)
        .filter(|dir| !dir.as_os_str().is_empty())
        .or_else(|| exe.parent())
        .unwrap_or_else(|| std::path::Path::new("."));
    tree.join("test-cache").join("ned")
}

#[cfg(not(test))]
pub fn root() -> PathBuf {
    chosen("NED_CACHE_DIR")
        .or_else(crate::doctor::toolchain::shared_cache)
        .unwrap_or_else(|| PathBuf::from(".cache/ned"))
}

pub fn build_env() -> [(&'static str, PathBuf); 3] {
    let root = root();
    [
        ("ZIG_GLOBAL_CACHE_DIR", root.join("zig")),
        ("NED_LIBGHOSTTY_CACHE", root.join("libghostty")),
        ("NED_TOOLCHAIN_CACHE", root.join("toolchains")),
    ]
}

pub fn chosen(name: &str) -> Option<PathBuf> {
    nonempty(env::var_os(name))
}

fn nonempty(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|dir| !dir.is_empty()).map(PathBuf::from)
}

pub fn build_dirs() -> [(&'static str, PathBuf); 3] {
    build_dirs_with(|name| env::var_os(name))
}

fn build_dirs_with(var: impl Fn(&str) -> Option<OsString>) -> [(&'static str, PathBuf); 3] {
    build_env().map(|(name, default)| (name, nonempty(var(name)).unwrap_or(default)))
}

pub fn toolchains() -> PathBuf {
    chosen("NED_TOOLCHAIN_CACHE").unwrap_or_else(|| root().join("toolchains"))
}

pub fn apply(cmd: &mut Command) {
    apply_with(cmd, |name| env::var_os(name));
}

fn apply_with(cmd: &mut Command, var: impl Fn(&str) -> Option<OsString>) {
    for (name, value) in build_env() {
        if nonempty(var(name)).is_none() {
            cmd.env(name, value);
        }
    }
}
