// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Files visited by buffers, with no file I/O on the core.

pub mod attribution;
pub mod conflict;
pub mod context;
pub mod diff;
pub mod encoding;
mod left_copies;
pub mod location;
pub mod marks;
pub mod privileged;
pub mod recover;
pub mod remote;
pub mod revert;
pub mod save;
pub mod sync;
pub mod visit;
pub mod wsl;

use std::io;
use std::path::{Path, PathBuf};

use ned_platform::fs::Stat;

use crate::registry::{RegisterError, Registrar};

pub const DIFF_KIND: &str = "diff";

/// Local files whose text is only available through the GnuPG viewer.
pub fn local_gpg(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(std::ffi::OsStr::new("gpg")))
        && !ned_platform::fs::ssh::is_remote(path)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileBinding {
    /// The path as given (buffers are keyed by it until the canonical path is known).
    pub path: PathBuf,
    pub canonical: Option<PathBuf>,
    /// Agent access checks must include former symlink targets. The buffer or its undo history
    /// may still contain their text.
    pub former: Vec<PathBuf>,
    /// Keep the last known metadata even after deletion.
    pub stat: Option<Stat>,
    /// xxh3-128 of the bytes written by the last save.
    pub saved_hash: Option<u128>,
    /// Distinguish a permissions lock from a buffer the user made read-only.
    pub write_protected: bool,
}

/// Withhold the entire buffer from agents if it quotes any protected file, even when the
/// buffer itself has no file.
#[derive(Clone, Debug, Default)]
pub struct Quotes(pub Vec<PathBuf>);

impl FileBinding {
    pub(crate) fn set_canonical(&mut self, real: Option<PathBuf>) {
        if self.canonical == real {
            return;
        }
        if let Some(old) = std::mem::replace(&mut self.canonical, real)
            && !self.former.contains(&old)
        {
            self.former.push(old);
        }
    }
}

pub fn io_reason(err: &io::Error) -> String {
    let text = err.to_string();
    let Some(code) = err.raw_os_error() else {
        return text;
    };
    let reason = text.strip_suffix(&format!(" (os error {code})")).unwrap_or(&text);
    if ned_platform::fs::privileged::may_be_privacy_denial(err) {
        format!("{reason}. Privacy & Security settings may restrict access")
    } else {
        reason.to_owned()
    }
}

/// Both paths must be absolute and lexically normalized. Equal paths yield an empty path.
pub fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for part in &to[common..] {
        out.push(part);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeFlavor {
    /// Powers of 1024 with bare prefixes (`4.2k`, `44M`).
    Plain,
    /// Powers of 1024 with IEC prefixes and the unit `B` (`512 B`, `2.6 GiB`).
    Iec,
    /// Powers of 1000 with bare prefixes.
    Si,
}

pub fn human_readable(size: u64, flavor: SizeFlavor, space: &str) -> String {
    // A `u64` never reaches past exbi.
    const PREFIXES: [&str; 7] = ["", "k", "M", "G", "T", "P", "E"];
    let power = if flavor == SizeFlavor::Si { 1000.0 } else { 1024.0 };
    let mut size = size as f64;
    let mut prefix = 0;
    while size >= power && prefix + 1 < PREFIXES.len() {
        size /= power;
        prefix += 1;
    }
    let (prefix, unit) = match (flavor, PREFIXES[prefix]) {
        (SizeFlavor::Iec, "") => ("", "B"),
        (SizeFlavor::Iec, "k") => ("K", "iB"),
        (SizeFlavor::Iec, prefix) => (prefix, "iB"),
        (_, prefix) => (prefix, ""),
    };
    let space = if prefix.is_empty() && unit.is_empty() {
        ""
    } else {
        space
    };
    let decimals = usize::from(size < 10.0 && (0.05..0.95).contains(&(size % 1.0)));
    format!("{size:.decimals$}{space}{prefix}{unit}")
}

/// The crate's installation list omits these submodules.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    marks::install(reg)?;
    privileged::install(reg)?;
    recover::install(reg)
}
