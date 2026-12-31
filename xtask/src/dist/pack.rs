// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Stage and pack the Linux archive. Clear the output directory first so a cached archive
//! of another version cannot be uploaded alongside it.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::layout::{Content, Item, Names, SUMS};
use crate::cmd;
use crate::tree;

/// The compressor and its level: releases are packed once and unpacked often.
const COMPRESS: &str = "zstd -19 -T0";

const EXECUTABLE: u32 = 0o755;
const READABLE: u32 = 0o644;

pub fn pack(out: &Path, names: &Names, items: &[Item], epoch: Option<u64>) -> Result<PathBuf> {
    tree::remove_dir_all_if_exists(out)?;
    let top = out.join(&names.top);
    for item in items {
        stage(&top, item)?;
    }
    write_sums(&top, items)?;
    // tar resolves relative paths from `out`.
    let archive = std::path::absolute(out.join(names.archive()))
        .with_context(|| format!("cannot resolve {}", out.display()))?;
    tar(out, &names.top, &archive, epoch)?;
    let sum = cmd::stdout(Command::new("sha256sum").arg(names.archive()).current_dir(out))?;
    fs::write(out.join(names.checksum()), sum)
        .with_context(|| format!("cannot write {}", out.join(names.checksum()).display()))?;
    Ok(archive)
}

fn stage(top: &Path, item: &Item) -> Result<()> {
    let path = top.join(&item.path);
    let parent = path.parent().context("an entry without a directory")?;
    make_dirs(top, parent)?;
    match &item.content {
        Content::File { source, executable } => {
            fs::copy(source, &path)
                .with_context(|| format!("cannot copy {} to {}", source.display(), path.display()))?;
            let mode = if *executable { EXECUTABLE } else { READABLE };
            set_mode(&path, mode)
        }
        Content::Link(target) => {
            symlink(target, &path).with_context(|| format!("cannot link {}", path.display()))
        }
    }
}

fn make_dirs(top: &Path, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    for ancestor in dir.ancestors().take_while(|a| a.starts_with(top)) {
        set_mode(ancestor, EXECUTABLE)?;
    }
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("cannot set the mode of {}", path.display()))
}

/// Keep the layout's sorted order so the checksum file is reproducible.
fn write_sums(top: &Path, items: &[Item]) -> Result<()> {
    let files: Vec<&str> = items
        .iter()
        .filter(|item| matches!(item.content, Content::File { .. }))
        .map(|item| item.path.as_str())
        .collect();
    let sums = cmd::stdout(Command::new("sha256sum").arg("--").args(&files).current_dir(top))?;
    fs::write(top.join(SUMS), sums).with_context(|| format!("cannot write {}", top.join(SUMS).display()))?;
    set_mode(&top.join(SUMS), READABLE)
}

fn tar(out: &Path, top: &str, archive: &Path, epoch: Option<u64>) -> Result<()> {
    let mut tar = Command::new("tar");
    tar.current_dir(out)
        .args(["--create", "--format=gnu", "--sort=name"])
        .args(["--owner=0", "--group=0", "--numeric-owner"])
        .arg(format!("--use-compress-program={COMPRESS}"));
    if let Some(epoch) = epoch {
        tar.arg(format!("--mtime=@{epoch}"));
    }
    tar.arg("--file").arg(archive).arg(top);
    let out = cmd::output(&mut tar)?;
    if !out.status.success() {
        bail!(
            "`{}` failed ({}): {}",
            cmd::describe(&tar),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dist::fixtures::fake_inputs;
    use crate::dist::layout;
    use crate::testdir::TestDir;

    #[test]
    fn packing_leaves_only_this_archive_in_its_directory() {
        let dir = TestDir::new("dist-stale");
        let items = layout::items(&fake_inputs(&dir)).unwrap();
        let out = dir.path().join("out");
        pack(
            &out,
            &Names::new("0.1.0", "x86_64", layout::System::Linux),
            &items,
            None,
        )
        .unwrap();
        fs::write(out.join("ned-0.0.9-x86_64-linux.tar.zst"), "an older release\n").unwrap();
        let names = Names::new("0.2.0", "x86_64", layout::System::Linux);
        let archive = pack(&out, &names, &items, None).unwrap();
        assert_eq!(archive, out.join(names.archive()));
        let mut left: Vec<String> = fs::read_dir(&out)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, [names.top.clone(), names.archive(), names.checksum()]);
    }
}
