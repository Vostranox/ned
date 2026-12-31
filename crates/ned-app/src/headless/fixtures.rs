// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The fixture is the initial directory of `scratch`, so `\[file.find]` starts there.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    pub fn new(root: &Path, files: &[(String, String)]) -> io::Result<Fixture> {
        let fixture = Fixture {
            dir: root.join("project"),
        };
        fs::create_dir_all(&fixture.dir)?;
        for (path, contents) in files {
            fixture.write(path, contents)?;
        }
        Ok(fixture)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.dir.join(relative)
    }

    pub fn write(&self, relative: &str, contents: &str) -> io::Result<()> {
        write_below(&self.path(relative), contents.as_bytes(), &[&self.dir])
    }

    pub fn read(&self, relative: &str) -> Option<String> {
        fs::read_to_string(self.path(relative)).ok()
    }
}

/// Reject symlinks before creating directories to keep writes inside the fixture.
pub(super) fn write_below(path: &Path, contents: &[u8], roots: &[&Path]) -> io::Result<()> {
    let outside = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a private fixture path: {}", path.display()),
        )
    };
    let root = roots
        .iter()
        .find(|root| path.starts_with(root))
        .ok_or_else(outside)?;
    if root.is_symlink() {
        return Err(outside());
    }
    let mut current = root.to_path_buf();
    for component in path.strip_prefix(root).map_err(|_| outside())?.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(outside());
        };
        current.push(name);
        if current.is_symlink() {
            return Err(outside());
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::isolation::Isolation;

    #[test]
    fn fixture_writes_stay_under_the_project() {
        let iso = Isolation::new().unwrap();
        let fixture = Fixture::new(iso.root(), &[]).unwrap();
        let outside = iso.root().join("outside");
        assert!(fixture.write("../outside", "bad").is_err());
        assert!(fixture.write(outside.to_str().unwrap(), "bad").is_err());
        assert!(!outside.exists());
        let inside = fixture.path("sub/file");
        fixture.write(inside.to_str().unwrap(), "ok").unwrap();
        assert_eq!(fixture.read("sub/file").as_deref(), Some("ok"));
        fs::create_dir(&outside).unwrap();
        if ned_platform::test_tools::symlink_or_skip(&outside, fixture.path("link")) {
            assert!(fixture.write("link/escape", "bad").is_err());
            assert!(!outside.join("escape").exists());
        }
    }
}
