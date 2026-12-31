// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;

use crate::cmd;

/// Lossy decoding can collapse distinct paths into the same key.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GitListing {
    pub paths: Vec<String>,
    /// Lossy names for diagnostics only.
    pub not_utf8: Vec<String>,
}

impl GitListing {
    fn parse(listing: &[u8]) -> GitListing {
        let mut parsed = GitListing::default();
        for name in listing.split(|b| *b == 0).filter(|name| !name.is_empty()) {
            match std::str::from_utf8(name) {
                Ok(path) => parsed.paths.push(path.to_owned()),
                Err(_) => parsed.not_utf8.push(String::from_utf8_lossy(name).into_owned()),
            }
        }
        parsed
    }
}

/// Skip missing or empty `.git` directories to avoid using a parent repository's index.
/// Linked worktrees have a `.git` file.
pub fn git_files(root: &Path, options: &[&str]) -> Result<Option<GitListing>> {
    let git = root.join(".git");
    if !git.try_exists()? || (git.is_dir() && fs::read_dir(&git)?.next().is_none()) {
        return Ok(None);
    }
    let listing = cmd::stdout_bytes(
        Command::new("git")
            .current_dir(root)
            .args(["ls-files", "-z"])
            .args(options),
    )?;
    Ok(Some(GitListing::parse(&listing)))
}

/// Keys are relative `/`-separated paths, honouring `.gitignore`.
pub fn files(root: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::new();
    let mut not_utf8 = Vec::new();
    let walk = WalkBuilder::new(root)
        .hidden(false)
        .parents(false)
        .ignore(false)
        .git_global(false)
        .git_exclude(false)
        .git_ignore(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| {
            let name = entry.file_name();
            !(name == ".git" || (entry.depth() == 1 && name == "target"))
        })
        .build();
    for entry in walk {
        let entry = entry.with_context(|| format!("cannot walk {}", root.display()))?;
        if entry.file_type().is_some_and(|t| t.is_dir()) || entry.depth() == 0 {
            continue;
        }
        let relative = entry.path().strip_prefix(root).context("walk left its root")?;
        if relative.to_str().is_none() {
            not_utf8.push(relative.display().to_string());
            continue;
        }
        files.insert(slash_path(relative), entry.into_path());
    }
    if !not_utf8.is_empty() {
        bail!(
            "these names in {} are not UTF-8; rename them: {}",
            root.display(),
            not_utf8.join(", ")
        );
    }
    Ok(files)
}

pub fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// A missing directory counts as empty. Any other error would leave the check incomplete.
pub fn dir_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("cannot list {}", dir.display())),
    };
    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("cannot list {}", dir.display()))?;
    paths.sort();
    Ok(paths)
}

/// Propagate permission errors so an unreadable path cannot pass for a missing one.
pub fn is_dir(path: &Path) -> Result<bool> {
    Ok(metadata(path)?.is_some_and(|meta| meta.is_dir()))
}

pub fn is_file(path: &Path) -> Result<bool> {
    Ok(metadata(path)?.is_some_and(|meta| meta.is_file()))
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot look at {}", path.display())),
    }
}

pub fn slash_path(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(crate) fn remove_dir_all_if_exists(dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("cannot remove {}", dir.display()))?;
    }
    Ok(())
}

pub(crate) fn fresh_dir(dir: &Path) -> Result<()> {
    remove_dir_all_if_exists(dir)?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_utf8_is_named_apart() {
        let dir = TestDir::new("git-files-bytes");
        dir.git(&["init", "-q"]);
        dir.write(&dir.path().join("a.md"), "");
        let name = ned_platform::test_tools::not_unicode("b", ".md");
        match fs::write(dir.path().join(&name), "") {
            Err(err) if ned_platform::test_tools::invalid_name_encoding(&err) => {
                eprintln!("skipped: the file system refuses names that are not UTF-8 ({err})");
                return;
            }
            other => other.unwrap(),
        }
        let listing = git_files(dir.path(), &["--others"]).unwrap().unwrap();
        assert_eq!(listing.paths, ["a.md"]);
        assert_eq!(listing.not_utf8, ["b\u{fffd}.md"]);
        let err = format!("{:#}", files(dir.path()).unwrap_err());
        assert!(err.contains("not UTF-8") && err.contains(".md"), "{err}");
    }

    #[test]
    fn a_missing_directory_lists_empty_and_an_unlistable_one_is_an_error() {
        let dir = TestDir::new("dir-entries");
        assert!(dir_entries(&dir.path().join("missing")).unwrap().is_empty());
        dir.write(&dir.path().join("b"), "");
        dir.write(&dir.path().join("a"), "");
        assert_eq!(
            dir_entries(dir.path()).unwrap(),
            [dir.path().join("a"), dir.path().join("b")]
        );
        assert!(
            dir_entries(&dir.path().join("a")).is_err(),
            "a file is not a directory"
        );
    }
}
