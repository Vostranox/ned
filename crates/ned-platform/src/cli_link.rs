// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Link the bundled client onto `PATH`. Replace only stale links to a missing `ned`.
//! Windows uses `ned --register` instead.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use ned_base::CancelToken;

use crate::dirs::test_guard_armed;
use crate::fs::{atomic, ops::publish_exclusive};

pub const NOT_NEEDED: Option<&str> = if cfg!(windows) {
    Some("On Windows, `ned --register` (run in ned's folder) puts ned.exe on your Path; no link is needed")
} else {
    None
};

const CLI: &str = "ned";

const DEFAULT_FOLDER: &str = ".local/bin";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Linked {
    Made,
    Already,
    Replaced,
}

#[must_use]
pub fn own_cli() -> Option<PathBuf> {
    let exe = crate::path::current_exe()?;
    let cli = exe
        .parent()?
        .join(format!("{CLI}{}", std::env::consts::EXE_SUFFIX));
    cli.is_file().then_some(cli)
}

#[must_use]
pub fn default_folder(home: &Path) -> PathBuf {
    home.join(DEFAULT_FOLDER)
}

#[must_use]
pub fn folders(home: &Path, path_var: Option<&OsStr>, cli: Option<&Path>) -> Vec<PathBuf> {
    let own = cli.and_then(Path::parent);
    let mut found = vec![default_folder(home)];
    for folder in path_var.map(std::env::split_paths).into_iter().flatten() {
        if folder.is_absolute()
            && Some(folder.as_path()) != own
            && !found.contains(&folder)
            && writable(&folder)
        {
            found.push(folder);
        }
    }
    found
}

#[must_use]
pub fn on_path(folder: &Path, path_var: Option<&OsStr>) -> bool {
    path_var
        .map(std::env::split_paths)
        .into_iter()
        .flatten()
        .any(|entry| entry == folder)
}

/// Cancellation takes effect only before the first filesystem change.
pub fn link(cli: &Path, folder: &Path, cancel: &CancelToken) -> io::Result<Linked> {
    refuse_unneeded()?;
    refuse_relative(folder)?;
    refuse_translocated(cli)?;
    refuse_real(folder)?;
    let at = folder.join(CLI);
    match std::fs::symlink_metadata(&at) {
        Ok(_) if links_to(&at, cli) => return Ok(Linked::Already),
        Ok(_) if stale(&at) => {
            refuse_cancelled(cancel)?;
            change_link(&at, stale, || symlink(cli, &at))?;
            return Ok(Linked::Replaced);
        }
        Ok(meta) => {
            let what = match std::fs::read_link(&at) {
                Ok(target) => format!("a link to {}", target.display()),
                Err(_) if meta.is_dir() => "a folder".to_owned(),
                Err(_) => "a file".to_owned(),
            };
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is {what}, not this ned; remove it or choose another folder",
                    at.display()
                ),
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    refuse_cancelled(cancel)?;
    std::fs::create_dir_all(folder)?;
    symlink(cli, &at)?;
    Ok(Linked::Made)
}

/// Remove only a link to `cli` or a stale link to a missing `ned`.
pub fn unlink(cli: Option<&Path>, folder: &Path, cancel: &CancelToken) -> io::Result<bool> {
    refuse_unneeded()?;
    refuse_relative(folder)?;
    refuse_real(folder)?;
    let at = folder.join(CLI);
    let ours = |path: &Path| cli.is_some_and(|cli| links_to(path, cli)) || stale(path);
    if !ours(&at) {
        return Ok(false);
    }
    refuse_cancelled(cancel)?;
    change_link(&at, ours, || Ok(()))?;
    Ok(true)
}

/// Check the entry we actually moved. A sibling keeps relative link targets intact.
fn change_link(
    at: &Path,
    accepts: impl FnOnce(&Path) -> bool,
    install: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let aside = atomic::temp_path(&atomic::parent_of(at)?, at)?;
    publish_exclusive(at, &aside)?;
    let result = if accepts(&aside) {
        install().and_then(|()| std::fs::remove_file(&aside))
    } else {
        Err(io::ErrorKind::AlreadyExists.into())
    };
    if let Err(err) = result {
        publish_exclusive(&aside, at).inspect_err(|restore| {
            tracing::warn!(target: "ned_platform", "could not restore {} from {}: {restore}", at.display(), aside.display());
        })?;
        return Err(err);
    }
    Ok(())
}

fn links_to(at: &Path, cli: &Path) -> bool {
    let is_link = std::fs::symlink_metadata(at).is_ok_and(|meta| meta.file_type().is_symlink());
    is_link
        && match (std::fs::canonicalize(at), std::fs::canonicalize(cli)) {
            (Ok(target), Ok(cli)) => target == cli,
            _ => false,
        }
}

/// Leave broken links alone unless their target was named `ned`.
fn stale(at: &Path) -> bool {
    let Ok(target) = std::fs::read_link(at) else {
        return false;
    };
    let named = target.file_name() == Some(OsStr::new(&format!("{CLI}{}", std::env::consts::EXE_SUFFIX)));
    named && matches!(std::fs::metadata(at), Err(err) if err.kind() == io::ErrorKind::NotFound)
}

/// A relative destination would resolve against the editor's working directory.
fn refuse_relative(folder: &Path) -> io::Result<()> {
    if folder.is_absolute() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} is not a full path: type /… or ~/…", folder.display()),
    ))
}

/// A link into App Translocation would break when the app moves.
fn refuse_translocated(cli: &Path) -> io::Result<()> {
    if !cfg!(target_os = "macos")
        || !cli
            .strip_prefix("/private/var/folders")
            .or_else(|_| cli.strip_prefix("/var/folders"))
            .is_ok_and(|path| {
                path.iter()
                    .collect::<Vec<_>>()
                    .windows(4)
                    .any(|p| p[0] == "T" && p[1] == "AppTranslocation" && p[3] == "d")
            })
    {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "this ned runs from a temporary copy macOS made (App Translocation): move ned.app to \
         Applications (or clear its quarantine) and run this again",
    ))
}

fn refuse_cancelled(cancel: &CancelToken) -> io::Result<()> {
    cancel.check().map_err(|_| io::ErrorKind::Interrupted.into())
}

fn refuse_unneeded() -> io::Result<()> {
    match NOT_NEEDED {
        Some(why) => Err(io::Error::new(io::ErrorKind::Unsupported, why)),
        None => Ok(()),
    }
}

fn refuse_real(folder: &Path) -> io::Result<()> {
    if !test_guard_armed() {
        return Ok(());
    }
    let real = crate::dirs::home().is_some_and(|home| default_folder(&home) == folder)
        || on_path(folder, std::env::var_os("PATH").as_deref());
    if real {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is the user's: tests link into scratch folders only",
                folder.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &Path, at: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

#[cfg(not(unix))]
fn symlink(_: &Path, _: &Path) -> io::Result<()> {
    refuse_unneeded()
}

#[cfg(unix)]
#[allow(unsafe_code, reason = "access(2) of a path")]
fn writable(folder: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(folder.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    folder.is_dir() && unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn writable(_: &Path) -> bool {
    false
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::fs;

    use super::*;

    fn scratch(name: &str) -> crate::test_tools::Scratch {
        crate::test_tools::Scratch::new(&format!("cli-link-{name}")).expect("scratch")
    }

    #[test]
    fn a_script_substituted_after_the_link_check_is_restored() {
        let dir = scratch("replaced");
        let at = dir.join(CLI);
        let gone = dir.join("old/ned");
        symlink(&gone, &at).unwrap();
        assert!(stale(&at));
        let script = dir.join("script");
        fs::write(&script, "keep").unwrap();
        fs::rename(script, &at).unwrap();
        let err = change_link(&at, stale, || symlink(&gone, &at)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&at).unwrap(), "keep");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn a_link_is_made_once_and_undone_and_another_ned_is_never_replaced() {
        let scratch = scratch("link");
        let dir = scratch.to_path_buf();
        let app = dir.join("ned.app/Contents/MacOS");
        fs::create_dir_all(&app).expect("scratch");
        let cli = app.join("ned");
        fs::write(&cli, "#!/bin/sh\n").expect("scratch");
        let bin = dir.join("home/.local/bin");
        assert_eq!(
            link(&cli, &bin, &CancelToken::never()).expect("scratch"),
            Linked::Made
        );
        assert_eq!(fs::read_link(bin.join("ned")).expect("scratch"), cli);
        assert_eq!(
            link(&cli, &bin, &CancelToken::never()).expect("scratch"),
            Linked::Already
        );

        let other = dir.join("other-ned");
        fs::write(&other, "").expect("scratch");
        let err = link(&other, &bin, &CancelToken::never()).expect_err("refused");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(
            !unlink(Some(&other), &bin, &CancelToken::never()).expect("scratch"),
            "another ned's link stays"
        );
        assert!(unlink(Some(&cli), &bin, &CancelToken::never()).expect("scratch"));
        assert!(fs::symlink_metadata(bin.join("ned")).is_err());

        fs::write(bin.join("ned"), "a ned of the user's").expect("scratch");
        let err = link(&cli, &bin, &CancelToken::never()).expect_err("refused");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(!unlink(Some(&cli), &bin, &CancelToken::never()).expect("scratch"));
        assert_eq!(
            fs::read_to_string(bin.join("ned")).expect("scratch"),
            "a ned of the user's"
        );
    }

    #[test]
    fn a_stale_link_is_replaced_and_removed_and_a_relative_or_translocated_one_refused() {
        let scratch = scratch("stale");
        let dir = scratch.to_path_buf();
        let cli = dir.join("new/ned.app/Contents/MacOS/ned");
        fs::create_dir_all(cli.parent().expect("scratch")).expect("scratch");
        fs::write(&cli, "#!/bin/sh\n").expect("scratch");
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).expect("scratch");
        let gone = dir.join("old/ned.app/Contents/MacOS/ned");
        symlink(&gone, &bin.join("ned")).expect("scratch");
        assert_eq!(
            link(&cli, &bin, &CancelToken::never()).expect("scratch"),
            Linked::Replaced
        );
        assert_eq!(fs::read_link(bin.join("ned")).expect("scratch"), cli);

        fs::remove_file(bin.join("ned")).expect("scratch");
        symlink(&gone, &bin.join("ned")).expect("scratch");
        assert!(
            unlink(None, &bin, &CancelToken::never()).expect("scratch"),
            "a stale link goes even without a bundled client"
        );
        assert!(fs::symlink_metadata(bin.join("ned")).is_err());

        symlink(&dir.join("old/editor"), &bin.join("ned")).expect("scratch");
        assert_eq!(
            link(&cli, &bin, &CancelToken::never())
                .expect_err("refused")
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(!unlink(Some(&cli), &bin, &CancelToken::never()).expect("scratch"));
        fs::remove_file(bin.join("ned")).expect("scratch");

        let err = link(&cli, Path::new("bin"), &CancelToken::never()).expect_err("refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            unlink(Some(&cli), Path::new("bin"), &CancelToken::never())
                .expect_err("refused")
                .kind(),
            io::ErrorKind::InvalidInput
        );
        let moved = Path::new("/private/var/folders/x/T/AppTranslocation/1/d/ned.app/Contents/MacOS/ned");
        assert!(refuse_translocated(Path::new("/opt/AppTranslocation/ned")).is_ok());
        if !cfg!(target_os = "macos") {
            assert!(refuse_translocated(moved).is_ok());
            return;
        }
        let err = link(moved, &bin, &CancelToken::never()).expect_err("refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(bin.join("ned")).is_err());
    }
}
