// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask dist [--check] [--tag <tag>]` builds the release archive for this system.

#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "tested everywhere, run on macOS")
)]
pub mod app;
#[cfg(target_os = "linux")]
mod check;
#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "the Linux archive's"))]
mod desktop;
#[cfg(target_os = "linux")]
mod elf;
#[cfg(test)]
mod fixtures;
#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "the Linux archive's"))]
mod layout;
mod macho;
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "tested everywhere, run on macOS")
)]
mod macos;
pub(crate) mod notices;
#[cfg(target_os = "linux")]
mod pack;
mod pe;
pub(crate) mod sha256;
#[cfg_attr(not(windows), allow(dead_code, reason = "tested everywhere, run on Windows"))]
mod windows;
mod zipped;

use std::env;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};

#[cfg(target_os = "linux")]
use self::layout::{Inputs, Names, System};
use crate::args::Args;
use crate::cargo::{self, Build, Graph};
#[cfg(target_os = "linux")]
use crate::cmd;
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::{license, lock};

const PROFILE: &str = "dist";

/// Override stripping here so ordinary `dist` builds keep the settings from `Cargo.toml`.
const STRIPPED: [&str; 4] = [
    "--config",
    "profile.dist.debug=false",
    "--config",
    "profile.dist.strip=\"symbols\"",
];

#[cfg(target_os = "linux")]
const TOOLS: [&str; 3] = ["tar", "zstd", "sha256sum"];

const VERSIONED: &str = "ned";

/// Only dist writes this file, while holding the target lock.
pub(super) const NOTICES: &str = "xtask/dist/THIRD_PARTY.md";

#[cfg(windows)]
pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    windows::run(repo, args)
}

#[cfg(target_os = "macos")]
pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    macos::run(repo, args)
}

#[cfg(target_os = "linux")]
pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let verify = args.flag("check");
    let tag = args.value("tag")?;
    args.finish()?;
    let _lock = lock_target_dir(&repo.target_dir())?;
    let version = version(repo)?;
    if let Some(tag) = &tag {
        check_tag(tag, &version)?;
    }
    require_tools()?;
    let desktop = repo.path(layout::DESKTOP);
    let entry_problems = desktop::problems(&desktop)?;
    if !entry_problems.is_empty() {
        return Ok(report::problems("dist", &entry_problems));
    }
    let notices = third_party(repo)?;
    let licences = repo.target_dir().join(layout::LICENCES_ENTRY);
    let licence_problems = notices::write(repo, &licences, None)?;
    if !licence_problems.is_empty() {
        return Ok(report::problems("dist", &licence_problems));
    }
    let (gui, cli) = build(repo, System::Linux, &[])?;
    let names = Names::new(&version, env::consts::ARCH, System::Linux);
    let items = layout::items(&Inputs {
        root: repo.root.clone(),
        gui,
        cli,
        notices,
        licences,
    })?;
    let out = repo.target_dir().join("archive");
    let archive = pack::pack(&out, &names, &items, source_date_epoch()?)?;
    println!("dist: {}", archive.display());
    if !verify {
        return Ok(Status::Pass);
    }
    Ok(report::problems("dist", &check::check(&out, &names, &items)?))
}

/// Dist runs share the notices and `archive/`. On macOS `app` also writes the bundle being packed.
/// Keep the returned file open through packing and verification.
fn lock_target_dir(target: &std::path::Path) -> Result<std::fs::File> {
    let path = target.join("xtask").join("dist.lock");
    lock::acquire(
        &path,
        &format!("dist: waiting for another dist run on {}", target.display()),
    )
}

fn version(repo: &Repo) -> Result<String> {
    let metadata = cargo::metadata(&repo.root, Graph::MembersOnly)?;
    metadata
        .members()
        .find(|package| package.name == VERSIONED)
        .map(|package| package.version.clone())
        .with_context(|| format!("the workspace has no package `{VERSIONED}`"))
}

fn check_tag(tag: &str, version: &str) -> Result<()> {
    if tag.strip_prefix('v') == Some(version) {
        return Ok(());
    }
    bail!("the tag `{tag}` does not name the workspace version {version}: tag the release `v{version}`")
}

#[cfg(target_os = "linux")]
fn require_tools() -> Result<()> {
    let missing: Vec<&str> = TOOLS
        .into_iter()
        .filter(|program| cmd::which(program).is_none())
        .collect();
    if !missing.is_empty() {
        bail!(
            "`cargo xtask dist` needs {} on PATH (GNU tar, zstd and coreutils)",
            missing.join(", ")
        );
    }
    Ok(())
}

fn third_party(repo: &Repo) -> Result<PathBuf> {
    let out = repo.target_dir().join(NOTICES);
    let problems = license::check(repo, &out)?;
    if report::problems("license", &problems) != Status::Pass {
        bail!("the licensing has problems; fix them before packing a release");
    }
    Ok(out)
}

fn build(repo: &Repo, system: layout::System, extra: &[&str]) -> Result<(PathBuf, PathBuf)> {
    println!("dist: building ned-editor and ned (profile {PROFILE}, stripped)");
    let mut build = Build::new(
        repo,
        ["build", "--locked", "--profile", PROFILE, "-p", "ned", "--bins"],
    )?;
    release_settings(build.command(), system);
    build.command().args(extra);
    let mut bins = build.executables(false)?;
    let gui = bins
        .remove("ned-editor")
        .context("cargo reported no ned-editor")?;
    let cli = bins.remove("ned").context("cargo reported no ned")?;
    Ok((gui, cli))
}

fn release_settings(command: &mut Command, system: layout::System) {
    command.args(STRIPPED).args(["--features", "ned-platform/dist"]);
    if system == layout::System::Macos {
        command.env("MACOSX_DEPLOYMENT_TARGET", macos::MIN_MACOS);
    }
}

/// Use one modification time for all entries so identical inputs produce identical archives.
fn source_date_epoch() -> Result<Option<u64>> {
    match env::var("SOURCE_DATE_EPOCH") {
        Ok(value) if !value.is_empty() => value
            .parse()
            .map(Some)
            .with_context(|| format!("SOURCE_DATE_EPOCH=`{value}` is not a number of seconds")),
        _ => Ok(None),
    }
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32> {
    let slice = bytes.get(at..at + 4).context("the file ends early")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn size(len: u64) -> String {
    const KIB: u64 = 1024;
    match len {
        len if len >= KIB * KIB => format!("{:.1} MiB", len as f64 / (KIB * KIB) as f64),
        len if len >= KIB => format!("{:.1} KiB", len as f64 / KIB as f64),
        len => format!("{len} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn every_release_build_excludes_the_developers_checkout() {
        for system in [
            layout::System::Linux,
            layout::System::Windows,
            layout::System::Macos,
        ] {
            let mut cmd = Command::new("cargo");
            release_settings(&mut cmd, system);
            assert!(cmd.get_args().any(|arg| arg == "ned-platform/dist"));
        }
    }

    #[test]
    fn a_dist_run_holds_its_target_directorys_lock() {
        let dir = TestDir::new("dist-lock");
        let path = dir.path().join("xtask").join("dist.lock");
        let held = lock_target_dir(dir.path()).unwrap();
        assert!(lock::try_acquire(&path).unwrap().is_none(), "a second run waits");
        drop(held);
        drop(lock::acquire_soon(&path));
    }
}
