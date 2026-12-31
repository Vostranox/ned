// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Project tree walks include hidden files but exclude `.git` by default.
//! Content searches share the CPU budget. The file finder can use up to eight I/O threads
//! even when the CPU pool is busy.

pub mod fd;

/// Flush the first hit immediately and any remainder before leaving the file or walk.
#[derive(Default)]
pub(crate) struct HitBatches {
    last: Option<std::time::Instant>,
}

impl HitBatches {
    pub(crate) fn ready(&mut self, len: usize) -> bool {
        let now = std::time::Instant::now();
        if len >= 256
            || self
                .last
                .is_none_or(|t| now.duration_since(t) >= std::time::Duration::from_millis(16))
        {
            self.last = Some(now);
            true
        } else {
            false
        }
    }
}

pub mod listing;

use std::path::Path;

use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use ned_base::{CpuBudget, CpuPermit, ErrorKind, Kinded, Prio};

pub use fd::{DepthBuckets, EntryKind, FdHit, FdQuery, KindFilter, Skipped};
pub use listing::{Expire, Lease, Listing, ListingCache, Timer};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IgnoreMode {
    /// Includes parent rules. `.gitignore` applies only in a repository.
    /// fd also reads `.fdignore` and rg reads `.rgignore`.
    #[default]
    Standard,
    /// Used by `-I`, `-u`, `--no-ignore` and `dir.find_files`.
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WalkError {
    #[error("walk cancelled")]
    Cancelled,
    /// The packed listing would exceed its offset range.
    #[error("file listing too large")]
    TooLarge,
    /// The directory where the walk starts could not be read.
    #[error("{0}")]
    Root(String),
    #[error("invalid glob: {0}")]
    Glob(String),
    #[error("{0}")]
    FileType(String),
    #[error("Search incomplete: {count} skipped ({first})")]
    Incomplete { count: usize, first: String },
    #[error(transparent)]
    Regex(#[from] crate::regex::RegexError),
}

impl Kinded for WalkError {
    fn kind(&self) -> ErrorKind {
        match self {
            WalkError::Root(_) => ErrorKind::Io,
            WalkError::Cancelled => ErrorKind::Cancelled,
            WalkError::TooLarge => ErrorKind::TooLarge,
            WalkError::Glob(_) | WalkError::FileType(_) => ErrorKind::InvalidArgument,
            WalkError::Incomplete { .. } => ErrorKind::Io,
            WalkError::Regex(e) => e.kind(),
        }
    }
}

pub(crate) const FD_IGNORE: &str = ".fdignore";

/// Glob overrides use `!x` to exclude `x`.
pub(crate) fn walker(
    root: &Path,
    mode: IgnoreMode,
    custom: &str,
    globs: &[&str],
) -> Result<WalkBuilder, WalkError> {
    let mut builder = WalkBuilder::new(root);
    let standard = mode == IgnoreMode::Standard;
    builder
        .hidden(false)
        .parents(standard)
        .ignore(standard)
        .git_ignore(standard)
        .git_global(standard)
        .git_exclude(standard)
        .require_git(true)
        .follow_links(false);
    if standard {
        builder.add_custom_ignore_filename(custom);
    }
    let mut overrides = OverrideBuilder::new(root);
    for glob in globs {
        overrides.add(glob).map_err(|e| WalkError::Glob(e.to_string()))?;
    }
    builder.overrides(overrides.build().map_err(|e| WalkError::Glob(e.to_string()))?);
    Ok(builder)
}

/// The calling job already holds the first thread's permit.
#[derive(Debug)]
pub(crate) struct Threads {
    pub(crate) count: usize,
    _permits: Vec<CpuPermit>,
}

pub(crate) fn threads(budget: Option<&CpuBudget>, max: usize) -> Threads {
    let permits: Vec<CpuPermit> = budget
        .map(|b| {
            std::iter::from_fn(|| b.try_acquire(Prio::Background))
                .take(max.saturating_sub(1))
                .collect()
        })
        .unwrap_or_default();
    Threads {
        count: permits.len() + 1,
        _permits: permits,
    }
}

/// Use `/` separators on every platform.
pub(crate) fn relative(root: &Path, path: &Path) -> String {
    ned_platform::path::relative(root, path)
}
