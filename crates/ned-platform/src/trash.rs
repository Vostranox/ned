// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Local trash for `dir.delete_by_moving_to_trash`. Windows and macOS handle the
//! move themselves. On other Unix systems we follow the freedesktop.org Trash spec.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
#[cfg(any(windows, target_os = "macos"))]
use std::{io, path::Path};

#[cfg(all(unix, not(target_os = "macos")))]
pub use xdg::{trash, trash_into};

/// Leave room under the 255-byte limit for `.trashinfo` and the suffix at `MAX_NAMES`.
const MAX_NAME_BYTES: usize = 255 - ".10000.trashinfo".len();

/// Only the trash name is truncated. The record keeps the full path.
pub(crate) fn trash_name(name: &OsStr) -> Cow<'_, OsStr> {
    if name.len() <= MAX_NAME_BYTES {
        return Cow::Borrowed(name);
    }
    let text = name.to_string_lossy();
    let mut end = MAX_NAME_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(OsString::from(&text[..end]))
}

/// Both system APIs use the current user's real trash, even with a private test home.
#[cfg(any(windows, target_os = "macos"))]
pub fn trash(path: &Path, entry: &crate::fs::EntryId) -> io::Result<()> {
    if crate::dirs::test_guard_armed() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the test guard keeps the user's trash",
        ));
    }

    // Report a missing entry as NotFound before the system turns it into a shell error.
    entry.check(&crate::fs::local::entry_id(path)?)?;

    #[cfg(windows)]
    return crate::fs::shell_windows::recycle(path, entry);
    #[cfg(target_os = "macos")]
    macos::trash(path)
}

#[cfg(all(test, any(windows, target_os = "macos")))]
#[test]
fn tests_cannot_use_the_system_trash() -> io::Result<()> {
    let dir = crate::test_tools::Scratch::new("system-trash")?;
    let file = dir.join("keep.txt");
    std::fs::write(&file, b"keep")?;
    let entry = crate::fs::local::entry_id(&file)?;

    assert_eq!(
        trash(&file, &entry).err().map(|e| e.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
    assert_eq!(std::fs::read(&file)?, b"keep");
    Ok(())
}

#[cfg(target_os = "macos")]
mod macos {
    use std::io;
    use std::path::Path;

    use ::trash::macos::{DeleteMethod, TrashContextExtMacos};
    use ::trash::{Error, TrashContext};

    /// `NSFileManager` avoids Finder's Automation prompt. It takes an absolute path,
    /// so an entry swapped in after the identity check goes to the Trash instead.
    pub(super) fn trash(path: &Path) -> io::Result<()> {
        let mut context = TrashContext::default();
        context.set_delete_method(DeleteMethod::NsFileManager);
        context.delete(path).map_err(|err| match err {
            Error::CanonicalizePath { .. } => io::Error::new(io::ErrorKind::NotFound, err.to_string()),
            err => io::Error::other(err.to_string()),
        })
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod xdg {
    //! Keep the trash on the same file system so rename never copies. Creating
    //! the `.trashinfo` record with `O_EXCL` first reserves the name.

    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    use std::path::{Component, Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::dirs::test_guard_armed;
    use crate::file_uri;
    use crate::fs::EntryId;
    use crate::time::{civil_from_days, load_local};

    const MAX_NAMES: u32 = 10_000;

    /// Moves `path` (absolute) to the trash of its file system while it is still `entry`.
    pub fn trash(path: &Path, entry: &EntryId) -> io::Result<()> {
        let home = home_trash()?;
        if test_guard_armed()
            && let Some(user_home) = std::env::var_os("HOME")
            && home.starts_with(user_home)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the test guard keeps the user's trash",
            ));
        }
        let trash = trash_dir_for(path, &home)?;
        trash_into(path, entry, &trash, SystemTime::now()).map(drop)
    }

    fn home_trash() -> io::Result<PathBuf> {
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory for the trash"))?;
        Ok(data.join("Trash"))
    }

    fn trash_dir_for(path: &Path, home: &Path) -> io::Result<PathBuf> {
        let dev = fs::symlink_metadata(path)?.dev();
        let home_dev = home
            .ancestors()
            .find_map(|p| fs::metadata(p).ok())
            .map(|m| m.dev());
        if home_dev == Some(dev) {
            return Ok(home.to_path_buf());
        }
        let top = top_dir(path, dev);
        let uid = current_uid();
        let shared = top.join(".Trash");
        // The Trash spec requires a sticky directory here and forbids following a symlink.
        let usable = fs::symlink_metadata(&shared)
            .is_ok_and(|m| m.is_dir() && m.mode() & 0o1000 != 0 && !m.file_type().is_symlink());
        if usable {
            return Ok(shared.join(uid.to_string()));
        }
        Ok(top.join(format!(".Trash-{uid}")))
    }

    #[allow(unsafe_code, reason = "getuid(2) has no safe wrapper")]
    fn current_uid() -> u32 {
        // SAFETY: getuid(2) has no preconditions and cannot fail.
        unsafe { libc::getuid() }
    }

    fn top_dir(path: &Path, dev: u64) -> PathBuf {
        let mut top = path.parent().unwrap_or(path).to_path_buf();
        while let Some(parent) = top.parent() {
            match fs::metadata(parent) {
                Ok(m) if m.dev() == dev => top = parent.to_path_buf(),
                _ => break,
            }
        }
        top
    }

    /// Returns the name in the trash, or `AlreadyExists` if every name is taken.
    /// Recheck `entry` before renaming. Another file could take its place while we write the record.
    pub fn trash_into(path: &Path, entry: &EntryId, trash: &Path, now: SystemTime) -> io::Result<String> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name to trash"))?;
        let name = super::trash_name(name.as_ref());
        let name = name.to_string_lossy();
        fs::symlink_metadata(path)?;
        let (files, info) = (trash.join("files"), trash.join("info"));
        for dir in [trash, &files, &info] {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let record = info_text(path, now);
        for n in 1..=MAX_NAMES {
            let taken = if n == 1 {
                name.to_string()
            } else {
                format!("{name}.{n}")
            };
            if files.join(&taken).symlink_metadata().is_ok() {
                continue;
            }
            let info_path = info.join(format!("{taken}.trashinfo"));
            let mut file = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&info_path)
            {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            };
            let written = file.write_all(record.as_bytes());
            drop(file);
            let moved = written.and_then(|()| {
                entry.check(&crate::fs::local::entry_id(path)?)?;
                fs::rename(path, files.join(&taken))
            });
            return match moved {
                Ok(()) => Ok(taken),
                Err(err) => match fs::remove_file(&info_path) {
                    Ok(()) => Err(err),
                    Err(left) => Err(crate::fs::ops::left_behind(&err, &info_path, &left)),
                },
            };
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "every trash name is taken",
        ))
    }

    /// The Trash spec uses a percent-encoded URI path and local time.
    fn info_text(path: &Path, now: SystemTime) -> String {
        let absolute: PathBuf = path
            .components()
            .filter(|c| !matches!(c, Component::CurDir))
            .collect();
        let encoded = file_uri::from_path(&absolute)
            .and_then(|uri| uri.strip_prefix("file://").map(str::to_owned))
            .unwrap_or_else(|| absolute.to_string_lossy().into_owned());
        format!("[Trash Info]\nPath={encoded}\nDeletionDate={}\n", local_date(now))
    }

    fn local_date(now: SystemTime) -> String {
        let secs = now
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        let t = secs.saturating_add(i64::from(load_local().offset_at(secs)));
        let (day, (y, m, d)) = (t.rem_euclid(86_400), civil_from_days(t.div_euclid(86_400)));
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
            day / 3600,
            day / 60 % 60,
            day % 60
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::fs::local::entry_id;

        #[cfg(target_os = "linux")]
        #[test]
        fn a_failed_record_write_releases_its_name() {
            if std::env::var_os("NED_TRASH_LIMIT_TEST").is_none() {
                let script = r#"trap '' XFSZ; ulimit -f 0; exec "$1" --exact trash::xdg::tests::a_failed_record_write_releases_its_name"#;
                let status = std::process::Command::new("sh")
                    .env("NED_TRASH_LIMIT_TEST", "1")
                    .args(["-c", script, "sh"])
                    .arg(std::env::current_exe().expect("test binary"))
                    .output()
                    .expect("child");
                assert!(status.status.success(), "{status:?}");
                return;
            }
            let dir = scratch("failed-write");
            let file = dir.join("source");
            fs::File::create_new(&file).expect("empty file");
            let trash = dir.join("trash");
            assert!(trash_now(&file, &trash, UNIX_EPOCH).is_err());
            assert!(file.exists());
            assert!(!trash.join("info/source.trashinfo").exists());
            fs::remove_dir_all(dir).expect("cleanup");
        }

        fn trash_now(file: &Path, trash: &Path, now: SystemTime) -> io::Result<String> {
            trash_into(file, &entry_id(file)?, trash, now)
        }

        fn scratch(name: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!("ned-trash-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("a scratch directory");
            dir
        }

        #[test]
        fn a_trashed_file_moves_with_its_record() {
            let dir = scratch("move");
            let file = dir.join("a b.txt");
            fs::write(&file, "x").expect("write");
            let trash = dir.join("Trash");
            let name = trash_now(&file, &trash, UNIX_EPOCH).expect("trashed");
            assert_eq!(name, "a b.txt");
            assert!(!file.exists());
            assert_eq!(
                fs::read_to_string(trash.join("files/a b.txt")).expect("moved"),
                "x"
            );
            let info = fs::read_to_string(trash.join("info/a b.txt.trashinfo")).expect("record");
            assert!(info.starts_with("[Trash Info]\nPath=/"), "{info}");
            assert!(info.contains("/a%20b.txt\n"), "percent-encoded: {info}");
            assert!(info.contains("DeletionDate=19"), "{info}");
            let _ = fs::remove_dir_all(&dir);
        }

        #[test]
        fn a_name_near_the_length_limit_gets_a_shorter_one_in_the_trash() {
            let dir = scratch("long");
            let trash = dir.join("Trash");
            for long in ["a".repeat(250), format!("x{}", "é".repeat(125))] {
                let file = dir.join(&long);
                for text in ["first", "second"] {
                    fs::write(&file, text).expect("write");
                    let name = trash_now(&file, &trash, UNIX_EPOCH).expect("trashed");
                    assert!(!file.exists());
                    assert_eq!(
                        fs::read_to_string(trash.join("files").join(&name)).expect("moved"),
                        text
                    );
                    let info = trash.join("info").join(format!("{name}.trashinfo"));
                    let info = fs::read_to_string(info).expect("record");
                    let whole = file_uri::from_path(Path::new(&format!("/{long}"))).expect("a URI");
                    let whole = whole.strip_prefix("file://").expect("a local path");
                    assert!(info.contains(&format!("{whole}\n")), "{info}");
                }
            }
            let _ = fs::remove_dir_all(&dir);
        }

        #[test]
        fn an_entry_that_took_the_name_stays_and_has_no_record() {
            let dir = scratch("replaced");
            let (folder, trash) = (dir.join("folder"), dir.join("Trash"));
            fs::create_dir(&folder).expect("a folder");
            let seen = entry_id(&folder).expect("an entry");
            fs::rename(&folder, dir.join("aside")).expect("moved away");
            fs::create_dir(&folder).expect("another folder");
            fs::write(folder.join("inside"), "valuable").expect("a file in it");
            let err = trash_into(&folder, &seen, &trash, SystemTime::now()).expect_err("refused");
            assert_eq!(err.to_string(), crate::fs::REPLACED);
            assert_eq!(
                fs::read_to_string(folder.join("inside")).expect("it stays"),
                "valuable"
            );
            for made in ["files", "info"] {
                assert_eq!(
                    fs::read_dir(trash.join(made)).expect("a folder").count(),
                    0,
                    "{made}"
                );
            }
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
