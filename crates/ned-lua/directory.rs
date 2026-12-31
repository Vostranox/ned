// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::io;
use std::path::{Path, PathBuf};

/// Neither the embedded runtime nor a scenario suite can use a partial listing.
pub fn paths(dir: &Path) -> impl Iterator<Item = PathBuf> {
    entries(
        dir,
        std::fs::read_dir(dir).map(|it| it.map(|e| e.map(|entry| entry.path()))),
    )
}

fn entries(
    dir: &Path,
    listing: io::Result<impl Iterator<Item = io::Result<PathBuf>>>,
) -> impl Iterator<Item = PathBuf> {
    let fail = move |err: io::Error| -> ! { panic!("cannot list {}: {err}", dir.display()) };
    listing
        .unwrap_or_else(|e| fail(e))
        .map(move |entry| entry.unwrap_or_else(|e| fail(e)))
}
