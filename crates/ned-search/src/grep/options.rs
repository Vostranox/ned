// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use crate::regex::CaseMode;
use crate::walk::IgnoreMode;

pub const USER_GLOBS: [&str; 2] = [
    "!TAGS",
    "!*.{git,zip,tar,gz,tgz,bz2,tbz2,xz,txz,zst,tzst,7z,rar,lz4,lzma,Z,jar,war}",
];

pub(crate) const RG_IGNORE: &str = ".rgignore";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrepOptions {
    pub ignore: IgnoreMode,
    /// Override globs (`!x` excludes `x`).
    pub globs: Vec<String>,
    /// Longer lines are reported without their text.
    pub max_columns: Option<usize>,
    /// Smart case applies across all words.
    pub case: CaseMode,
    pub fixed_strings: bool,
    /// `true` excludes the ripgrep type (`-T`). Type filters run after ignore rules.
    pub types: Vec<(String, bool)>,
    /// Limit matching lines per file, as in `rg -m`.
    pub max_count: Option<u64>,
}

impl Default for GrepOptions {
    fn default() -> Self {
        GrepOptions {
            ignore: IgnoreMode::Standard,
            globs: USER_GLOBS.iter().map(|g| (*g).to_owned()).collect(),
            max_columns: Some(1000),
            case: CaseMode::Smart,
            fixed_strings: false,
            types: Vec::new(),
            max_count: None,
        }
    }
}
