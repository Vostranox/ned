// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fs;

use super::super::local::stat_path;
use super::super::{FileId, not_as_expected};
use super::*;
use crate::test_tools::{Scratch, symlink_or_skip};

fn scratch(name: &str) -> Scratch {
    Scratch::new(&format!("named-{name}")).unwrap()
}

fn with_copies(dir: &Path) -> SaveRequest {
    SaveRequest {
        copies: Some(dir.join("copies")),
        ..SaveRequest::default()
    }
}

fn expecting(expect: Expect) -> SaveRequest {
    SaveRequest {
        expect,
        create_parents: true,
        ..SaveRequest::default()
    }
}

fn acting_at(
    step: Step,
    name: &Path,
    data: &[u8],
    request: &SaveRequest,
    act: impl FnOnce() -> io::Result<()>,
) -> io::Result<SavedFile> {
    let mut act = Some(act);
    save_hooked(name, data, request, &Saver::current(), &mut |at| {
        if at == step
            && let Some(act) = act.take()
        {
            return act();
        }
        Ok(())
    })
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn entries_if_any(dir: &Path) -> Vec<String> {
    if dir.exists() { entries(dir) } else { Vec::new() }
}

#[test]
fn a_later_writer_cannot_supply_metadata_for_our_text() {
    let dir = scratch("later-writer");
    let path = dir.join("file");
    fs::write(&path, "before").unwrap();
    let saved = acting_at(Step::Published, &path, b"old", &SaveRequest::default(), || {
        fs::write(&path, b"rewritten in place")
    })
    .unwrap();
    let rewritten = stat_path(&path).unwrap();
    assert_eq!(rewritten.id, saved.stat.id);
    assert_eq!(saved.stat.len, 3);
    assert_ne!(rewritten.len, saved.stat.len);
}

#[test]
fn the_last_check_compares_the_bytes_for_replacement_and_in_place() {
    let dir = scratch("rewritten");
    let path = dir.join("file");
    let original = b"first";
    for (step, hash_prefix) in [
        (Step::Publishing, None),
        (Step::Publishing, Some(3)), // Only a preview was read.
        (Step::Copied, None),
    ] {
        fs::write(&path, original).unwrap();
        if step == Step::Copied {
            fs::hard_link(&path, dir.join("other")).unwrap();
        }
        let stat = stat_path(&path).unwrap();
        let read = &original[..hash_prefix.unwrap_or(original.len())];
        let request = SaveRequest {
            expect: Expect::of(Some(&stat)),
            expected_hash: Some(xxhash_rust::xxh3::xxh3_128(read)),
            hash_prefix,
            ..with_copies(&dir)
        };
        let result = acting_at(step, &path, b"mine", &request, || {
            fs::write(&path, "other")?;
            crate::test_tools::set_modified(&path, stat.mtime.unwrap())
        });
        assert!(not_as_expected(&result.unwrap_err()), "{step:?}");
        assert_eq!(fs::read(&path).unwrap(), b"other");
    }
}

#[test]
fn a_file_other_than_the_expected_one_is_kept() {
    let dir = scratch("expect");
    let (path, other) = (dir.join("file"), dir.join("other"));
    fs::write(&path, "theirs").unwrap();
    fs::write(&other, "other").unwrap();
    let seen = Revision::from(&stat_path(&path).unwrap());
    let earlier = seen.mtime.map(|at| at - std::time::Duration::from_micros(1));
    let others = [
        Revision::from(&stat_path(&other).unwrap()),
        Revision { links: 2, ..seen },
        Revision { len: 7, ..seen },
        Revision {
            mtime: earlier,
            ..seen
        },
    ];
    for expect in others.map(Expect::Present).into_iter().chain([Expect::Absent]) {
        let err = save_named(&path, b"ours", &expecting(expect)).unwrap_err();
        assert!(not_as_expected(&err), "{expect:?}: {err}");
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
    }
    let unknown = Revision {
        id: None,
        links: 0,
        mtime: None,
        ..seen
    };
    for revision in [seen, unknown] {
        fs::write(&path, "theirs").unwrap();
        crate::test_tools::set_modified(&path, seen.mtime.unwrap()).unwrap();
        let now = Revision {
            id: stat_path(&path).unwrap().id.filter(|_| revision.id.is_some()),
            ..revision
        };
        save_named(&path, b"ours", &expecting(Expect::Present(now))).unwrap();
    }
    save_named(&path, b"ours", &expecting(Expect::Any)).unwrap();
    fs::remove_file(&path).unwrap();
    let err = save_named(&path, b"ours", &expecting(Expect::Present(seen))).unwrap_err();
    assert!(not_as_expected(&err), "{err}");
    assert_eq!(entries(&dir), ["other"], "a file that is gone is not made again");
    let err = save_named(&dir, b"ours", &SaveRequest::default()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::IsADirectory, "{err}");
}

#[test]
fn a_file_made_before_a_new_one_is_published_is_kept() {
    let dir = scratch("creator");
    let (path, link) = (dir.join("file"), dir.join("link"));
    let mut names = vec![path.clone()];
    if symlink_or_skip("file", &link) {
        let entry = SaveRequest {
            no_follow: true,
            ..expecting(Expect::Absent)
        };
        let err = save_named(&link, b"ours", &entry).unwrap_err();
        assert!(not_as_expected(&err), "{err}");
        assert!(!path.exists());
        names.push(link);
    }
    for name in names {
        let err = acting_at(
            Step::Publishing,
            &name,
            b"ours",
            &expecting(Expect::Absent),
            || fs::write(&path, "theirs"),
        )
        .unwrap_err();
        assert!(not_as_expected(&err), "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
        assert!(!entries(&dir).iter().any(|name| name.contains(".tmp.")));
        fs::remove_file(&path).unwrap();
    }
    let saved = acting_at(Step::Publishing, &path, b"ours", &SaveRequest::default(), || {
        fs::write(&path, "theirs")
    })
    .unwrap();
    assert_eq!(saved.how, How::Replace);
    assert_eq!(fs::read(&path).unwrap(), b"ours");
}

#[test]
fn a_link_changed_during_the_save_fails_it_and_names_the_text() {
    let dir = scratch("retarget");
    let (link, a, b) = (dir.join("link"), dir.join("a"), dir.join("b"));
    if !symlink_or_skip("a", &link) {
        return;
    }
    let request = expecting(Expect::Absent);
    let err = acting_at(Step::Publishing, &link, b"text", &request, || {
        fs::remove_file(&link)?;
        crate::test_tools::symlink("b", &link)
    })
    .unwrap_err();
    let real = crate::path::canonical(&a).unwrap();
    assert_eq!(Astray::of(&err), Some(&Astray::new(&link, Some(real), true)));
    assert!(!not_as_expected(&err));
    assert_eq!(fs::read(&a).unwrap(), b"text", "nothing is removed");
    assert!(!b.exists());

    fs::write(&b, "theirs").unwrap();
    fs::remove_file(&a).unwrap();
    fs::remove_file(&link).unwrap();
    crate::test_tools::symlink("a", &link).unwrap();
    let err = acting_at(Step::Published, &link, b"text", &request, || {
        fs::remove_file(&link)?;
        crate::test_tools::symlink("b", &link)
    })
    .unwrap_err();
    let real = crate::path::canonical(&a).unwrap();
    assert_eq!(Astray::of(&err), Some(&Astray::new(&link, Some(real), false)));
    assert_eq!(fs::read(&b).unwrap(), b"theirs");
}

#[test]
fn a_file_moved_away_during_a_write_in_place_is_named() {
    let dir = scratch("moved-away");
    let (a, b, moved) = (dir.join("a"), dir.join("b"), dir.join("moved"));
    fs::write(&a, "old").unwrap();
    fs::hard_link(&a, &b).unwrap();
    let err = acting_at(Step::Published, &a, b"new", &with_copies(&dir), || {
        fs::rename(&a, &moved)?;
        // The system names the file by the one name it has left.
        fs::remove_file(&b)
    })
    .unwrap_err();
    assert_eq!(fs::read(&moved).unwrap(), b"new");
    let real = crate::path::canonical(&moved).unwrap();
    assert_eq!(Astray::of(&err), Some(&Astray::new(&a, Some(real), true)));
}

#[test]
fn every_name_of_a_file_shows_the_saved_text() {
    let dir = scratch("names");
    let (a, b) = (dir.join("a"), dir.join("b"));
    fs::write(&a, "the old and longer text").unwrap();
    fs::hard_link(&a, &b).unwrap();
    let id = stat_path(&a).unwrap().id;
    let saved = save_named(&b, b"new text", &with_copies(&dir)).unwrap();
    assert_eq!(saved.how, How::InPlace);
    assert_eq!(fs::read(&a).unwrap(), b"new text");
    assert_eq!(fs::read(&b).unwrap(), b"new text");
    assert_eq!(saved.stat, stat_path(&b).unwrap());
    assert_eq!(saved.stat.id, id);
    assert_eq!(entries(&dir.join("copies")), [""; 0], "the copy went");
    assert_eq!(entries(&dir), ["a", "b", "copies"]);

    // A confirmed overwrite of a protected file may split hard links.
    let request = SaveRequest {
        replace_protected: true,
        ..with_copies(&dir)
    };
    assert_eq!(save_named(&b, b"split", &request).unwrap().how, How::Replace);
    assert_eq!(fs::read(&a).unwrap(), b"new text");
}

#[test]
fn a_file_changed_before_the_save_changes_it_is_kept() {
    let dir = scratch("late");
    let (a, b, late, theirs) = (dir.join("a"), dir.join("b"), dir.join("late"), dir.join("theirs"));
    // A second write within one tick of the clock would look the same.
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    for (names, last) in [(1, Step::Publishing), (2, Step::Copied)] {
        for step in [Step::Resolved, last] {
            for what in ["replaced", "rewritten", "same stamp", "linked"] {
                for path in [&a, &b, &late] {
                    let _ = fs::remove_file(path);
                }
                fs::write(&a, "the old text").unwrap();
                crate::test_tools::set_modified(&a, past).unwrap();
                if names == 2 {
                    fs::hard_link(&a, &b).unwrap();
                }
                let request = SaveRequest {
                    expect: Expect::of(stat_path(&a).ok().as_ref()),
                    expected_hash: (what == "same stamp")
                        .then(|| xxhash_rust::xxh3::xxh3_128(b"the old text")),
                    ..with_copies(&dir)
                };
                let act = || match what {
                    "replaced" => {
                        fs::write(&theirs, "their text !")?;
                        fs::rename(&theirs, &a)
                    }
                    "rewritten" => fs::write(&a, "their text !"),
                    "same stamp" => {
                        fs::write(&a, "their text !")?;
                        crate::test_tools::set_modified(&a, past)
                    }
                    _ => fs::hard_link(&a, &late),
                };
                let err = acting_at(step, &a, b"ours", &request, act).unwrap_err();
                assert!(not_as_expected(&err), "{names} {step:?} {what}: {err}");
                let kept: &[u8] = if what == "linked" {
                    b"the old text"
                } else {
                    b"their text !"
                };
                assert_eq!(fs::read(&a).unwrap(), kept, "{names} {step:?} {what}");
                if names == 2 {
                    let kept = if matches!(what, "rewritten" | "same stamp") {
                        kept
                    } else {
                        b"the old text"
                    };
                    assert_eq!(fs::read(&b).unwrap(), kept, "{step:?} {what}");
                }
                let left = entries(&dir)
                    .into_iter()
                    .chain(entries_if_any(&dir.join("copies")));
                let left: Vec<_> = left
                    .filter(|name| !["a", "b", "late", "copies"].contains(&name.as_str()))
                    .collect();
                assert_eq!(left, [""; 0], "{names} {step:?} {what}");
            }
        }
    }
    let request = SaveRequest {
        expect: Expect::of(stat_path(&a).ok().as_ref()),
        ..with_copies(&dir)
    };
    assert_eq!(save_named(&a, b"ours", &request).unwrap().how, How::InPlace);
    assert_eq!(fs::read(&late).unwrap(), b"ours");
}

#[test]
fn a_failed_write_in_place_names_the_copy_of_the_old_text() {
    let dir = scratch("failed-write");
    let (a, b) = (dir.join("a"), dir.join("b"));
    fs::write(&a, "the old text").unwrap();
    fs::hard_link(&a, &b).unwrap();
    let request = with_copies(&dir);
    for (step, broken) in [(Step::Copied, false), (Step::Written, true)] {
        let err = acting_at(step, &a, b"new", &request, || {
            Err(io::ErrorKind::StorageFull.into())
        })
        .unwrap_err();
        let copy = entries(&dir.join("copies"))
            .into_iter()
            .find(|name| !name.ends_with(".path"))
            .expect("the copy stays");
        let copy = dir.join("copies").join(copy);
        assert_eq!(fs::read(&copy).unwrap(), b"the old text");
        assert!(err.to_string().contains(&*crate::path::shown(&copy)), "{err}");
        assert_eq!(fs::read(&b).unwrap() == b"new", broken);
        fs::remove_dir_all(dir.join("copies")).unwrap();
        fs::write(&a, "the old text").unwrap();
    }
    let err = acting_at(Step::Written, &a, b"new", &request, || fs::write(&b, "theirs")).unwrap_err();
    assert!(
        err.to_string()
            .contains(&*crate::path::shown(&dir.join("copies"))),
        "{err}"
    );
}

#[test]
fn a_failed_safety_copy_leaves_the_file_alone() {
    let dir = scratch("failed-copy");
    let (a, b) = (dir.join("a"), dir.join("b"));
    fs::write(&a, "old").unwrap();
    fs::hard_link(&a, &b).unwrap();
    let full = || Err(io::ErrorKind::StorageFull.into());
    let err = acting_at(Step::Copying, &a, b"new", &with_copies(&dir), full).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::StorageFull);
    let copies = dir.join("copies");
    assert!(err.to_string().contains(&*crate::path::shown(&copies)), "{err}");
    fs::write(dir.join("copies"), "a file in the way").unwrap();
    for request in [with_copies(&dir), SaveRequest::default()] {
        let err = save_named(&a, b"new", &request).unwrap_err();
        assert_ne!(
            err.kind(),
            io::ErrorKind::PermissionDenied,
            "no reason to ask for root: {err}"
        );
        assert!(!not_as_expected(&err), "the file did not change: {err}");
        assert_eq!(fs::read(&b).unwrap(), b"old");
    }
    assert_eq!(entries(&dir), ["a", "b", "copies"]);
}

#[test]
fn copies_of_ended_saves_are_found_once_and_old_ones_go() {
    use super::super::save_copies::{LeftCopy, left, told};
    let dir = scratch("left");
    let copies = dir.join("copies");
    let month = std::time::Duration::from_secs(30 * 24 * 60 * 60);
    assert_eq!(left(&copies, month).unwrap(), [], "no directory, no copies");
    let file = dir.join(if cfg!(windows) { "line" } else { "line\nbreak" });
    fs::write(dir.join("source"), "old text").unwrap();
    let mut source = File::open(dir.join("source")).unwrap();
    let id = FileId { dev: 7, ino: 9 };
    let copy = SafetyCopy::make(&copies, &file, id, &mut source).unwrap();
    assert_eq!(left(&copies, month).unwrap(), [], "its save still runs");
    // The same copy, made by a process that is gone.
    let name = copy.path().file_name().unwrap().to_str().unwrap();
    let ended = name.replace(&format!("-{}-", std::process::id()), "-4294967294-");
    fs::rename(copy.path(), copies.join(&ended)).unwrap();
    fs::rename(
        copies.join(format!("{name}.path")),
        copies.join(format!("{ended}.path")),
    )
    .unwrap();
    let found = left(&copies, month).unwrap();
    let expected = LeftCopy {
        referent: file.clone(),
        id: Some(id),
        path: copies.join(&ended),
    };
    assert_eq!(found, [expected]);
    fs::write(&file, "another file's").unwrap();
    assert_eq!(
        left(&copies, month).unwrap()[0].id,
        None,
        "its identity is not told by the path now"
    );
    told(&found[0]).unwrap();
    assert_eq!(left(&copies, month).unwrap(), [], "told once");
    assert_eq!(fs::read(copies.join(&ended)).unwrap(), b"old text", "and kept");
    let old = std::time::SystemTime::now() - 2 * month;
    for entry in entries(&copies) {
        crate::test_tools::set_modified(&copies.join(entry), old).unwrap();
    }
    assert_eq!(left(&copies, month).unwrap(), []);
    assert_eq!(entries(&copies), [""; 0]);
}

#[test]
fn the_copy_of_a_save_that_was_killed_is_found() {
    use super::super::save_copies::left_since;
    let dir = scratch("killed-helper");
    let copies = dir.join("copies");
    let (file, link) = (dir.join("file"), dir.join("link"));
    fs::write(dir.join("source"), "old text").unwrap();
    let mut source = File::open(dir.join("source")).unwrap();
    let id = FileId { dev: 7, ino: 9 };
    let begun = std::time::SystemTime::now();
    assert_eq!(left_since(&copies, &file, Some(id), begun), None, "no directory");
    let copy = SafetyCopy::make(&copies, &file, id, &mut source).unwrap();
    let found = |path: &Path, id, since| left_since(&copies, path, id, since);
    assert_eq!(found(&file, None, begun).as_deref(), Some(copy.path()));
    assert_eq!(found(&link, Some(id), begun).as_deref(), Some(copy.path()));
    assert_eq!(found(&link, None, begun), None, "another file's");
    let later = begun + std::time::Duration::from_secs(60);
    assert_eq!(found(&file, Some(id), later), None, "an earlier save's");
    copy.discard();
    assert_eq!(found(&file, Some(id), begun), None);
}

#[cfg(unix)]
mod on_unix {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::*;

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn closed<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
        set_mode(dir, 0o555);
        let result = f();
        set_mode(dir, 0o755);
        result
    }

    #[test]
    fn no_directory_is_made_where_a_link_or_a_dot_leads() {
        let dir = scratch("unmounted");
        symlink(dir.join("mnt/usb"), dir.join("usb")).unwrap();
        symlink("missing/../notes", dir.join("dots")).unwrap();
        symlink("missing/", dir.join("slash")).unwrap();
        for name in ["usb/notes", "usb/new/notes", "dots", "slash", "missing/../notes"] {
            let err = save_named(&dir.join(name), b"x", &expecting(Expect::Absent)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::NotFound, "{name}: {err}");
            assert_eq!(entries(&dir), ["dots", "slash", "usb"], "{name}");
        }
        // Simulate a volume unmounted since the file was opened.
        symlink(dir.join("mnt/usb/notes"), dir.join("file")).unwrap();
        let request = expecting(Expect::of(stat_path(&dir).ok().as_ref()));
        assert!(save_named(&dir.join("file"), b"x", &request).is_err());
        assert!(!dir.join("mnt").exists());
    }

    #[test]
    fn another_users_link_in_a_shared_directory_is_not_followed() {
        // `/tmp` is root's and open to everyone. The link is this user's and the saver someone else.
        let dir = scratch("hop");
        let target = dir.join("target");
        fs::write(&target, "kept").unwrap();
        let link = Path::new("/tmp").join(format!("link-of-a-save-{}", std::process::id()));
        let _ = fs::remove_file(&link);
        let shared = fs::metadata("/tmp").unwrap();
        if shared.mode() & 0o1002 != 0o1002 || shared.uid() != 0 {
            eprintln!("skipped: /tmp is not a shared directory of root's");
            return;
        }
        symlink(&target, &link).unwrap();
        let me = fs::symlink_metadata(&link).unwrap().uid();
        let save = |uid| {
            save_hooked(&link, b"new", &with_copies(&dir), &Saver::user(uid), &mut |_| {
                Ok(())
            })
        };
        let stranger = save(me + 1);
        let kept = fs::read(&target).unwrap();
        let mine = save(me);
        fs::remove_file(&link).unwrap();
        assert!(stranger.is_err());
        assert_eq!(kept, b"kept");
        mine.expect("the user's own link");
        assert_eq!(fs::read(&target).unwrap(), b"new");
    }

    #[test]
    fn a_file_in_a_directory_without_room_is_written_in_place() {
        let dir = scratch("closed");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let (file, twin) = (sub.join("file"), dir.join("twin"));
        fs::write(&file, "the old text").unwrap();
        fs::hard_link(&file, &twin).unwrap();
        let alone = sub.join("alone");
        fs::write(&alone, "old").unwrap();
        let request = with_copies(&dir);
        let (linked, single, new) = closed(&sub, || {
            (
                save_named(&file, b"new text", &request),
                save_named(&alone, b"new text", &request),
                save_named(&sub.join("new"), b"x", &request),
            )
        });
        for saved in [linked, single] {
            assert_eq!(saved.unwrap().how, How::InPlace);
        }
        assert_eq!(fs::read(&twin).unwrap(), b"new text", "both names hold the edit");
        let one_name = SaveRequest {
            no_follow: true,
            replace_protected: true,
            ..with_copies(&dir)
        };
        let refused = closed(&sub, || save_named(&file, b"only here", &one_name));
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&twin).unwrap(), b"new text");
        assert_eq!(fs::read(&alone).unwrap(), b"new text");
        assert_eq!(entries(&dir.join("copies")), [""; 0]);
        assert_eq!(
            new.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
            "a new file needs a writable directory"
        );
        set_mode(&alone, 0o444);
        let refused = closed(&sub, || save_named(&alone, b"x", &request));
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn a_write_in_place_keeps_the_set_id_bits() {
        let dir = scratch("set-id");
        for mode in [0o4755, 0o2755, 0o6711] {
            let (file, twin) = (dir.join(format!("{mode:o}")), dir.join(format!("{mode:o}.twin")));
            fs::write(&file, "old").unwrap();
            fs::hard_link(&file, &twin).unwrap();
            set_mode(&file, mode);
            let saved = save_named(&file, b"new", &with_copies(&dir)).unwrap();
            assert_eq!(saved.how, How::InPlace);
            assert_eq!(fs::read(&twin).unwrap(), b"new");
            assert_eq!(
                fs::metadata(&twin).unwrap().mode() & 0o7777,
                mode,
                "{:o}",
                saved.stat.mode
            );
            assert_eq!(saved.stat, stat_path(&file).unwrap());
        }
    }

    #[test]
    fn a_write_only_file_is_replaced_or_written_without_a_copy() {
        let dir = scratch("write-only");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let (file, twin) = (sub.join("file"), dir.join("twin"));
        fs::write(&file, "the old text").unwrap();
        set_mode(&file, 0o200);
        let request = with_copies(&dir);
        let saved = closed(&sub, || save_named(&file, b"new", &request)).unwrap();
        assert_eq!(saved.how, How::InPlace);
        assert_eq!((saved.stat.id, saved.stat.mtime), (None, None), "no baseline");
        fs::hard_link(&file, &twin).unwrap();
        let refused = closed(&sub, || save_named(&file, b"newer", &request)).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::Other);
        set_mode(&twin, 0o600);
        assert_eq!(fs::read(&twin).unwrap(), b"new");
        set_mode(&twin, 0o200);
        assert_eq!(save_named(&file, b"newer", &request).unwrap().how, How::Replace);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o7777, 0o200);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn file_mounts_use_the_checked_write_in_place() {
        const DIR: &str = "NED_SAVE_MOUNT_TEST";
        if let Some(dir) = std::env::var_os(DIR) {
            check_mounts(Path::new(&dir));
            return;
        }

        let dir = scratch("mount");
        for sub in ["rw", "ro", "small"] {
            fs::create_dir(dir.join(sub)).unwrap();
        }
        for name in ["rw/file", "ro/file", "rw/full", "rw/swapped", "other", "source"] {
            fs::write(dir.join(name), name).unwrap();
        }
        let namespace = |program: &Path, args: &[&str]| {
            Command::new("unshare")
                .args(["--user", "--map-root-user", "--mount", "sh", "-ec"])
                .arg(
                    r#"cd "$0"
                    mount --bind rw rw
                    mount --bind ro ro
                    mount -o remount,bind,ro ro
                    mount --bind source rw/file
                    mount --bind source ro/file
                    mount -t tmpfs -o size=64k tmpfs small
                    printf original > small/source
                    mount --bind small/source rw/full
                    exec "$@""#,
                )
                .arg(&*dir)
                .arg(program)
                .args(args)
                .env(DIR, &*dir)
                .status()
        };
        if !namespace(Path::new("true"), &[]).is_ok_and(|status| status.success()) {
            eprintln!("skipped: cannot make private file mounts");
            return;
        }
        let name = "fs::named::tests::on_unix::file_mounts_use_the_checked_write_in_place";
        let status = namespace(&std::env::current_exe().unwrap(), &["--exact", name]).unwrap();
        assert!(status.success(), "{status}");
        assert_eq!(fs::read(dir.join("source")).unwrap(), b"ro");
        assert_eq!(fs::read(dir.join("other")).unwrap(), b"other");
        assert_eq!(fs::read(dir.join("rw/swapped")).unwrap(), b"rw/swapped");
        assert_eq!(entries(&dir.join("rw")), ["file", "full", "swapped"]);
    }

    #[cfg(target_os = "linux")]
    fn check_mounts(dir: &Path) {
        let request = |path: &Path| SaveRequest {
            expect: Expect::of(Some(&stat_path(path).unwrap())),
            expected_hash: Some(xxhash_rust::xxh3::xxh3_128(&fs::read(path).unwrap())),
            ..with_copies(dir)
        };
        for sub in ["rw", "ro"] {
            let path = dir.join(sub).join("file");
            let before = stat_path(&path).unwrap();
            let saved = save_named(&path, sub.as_bytes(), &request(&path)).unwrap();
            assert_eq!(saved.how, How::InPlace);
            assert_eq!(saved.stat.id, before.id);
            assert_eq!(saved.stat, stat_path(&path).unwrap());
            assert!(crate::fs::atomic::replace(&path, b"state", None).is_err());
            assert_eq!(fs::read(dir.join("source")).unwrap(), sub.as_bytes());
            assert_eq!(entries(&dir.join("copies")), [""; 0]);
        }

        let path = dir.join("rw/swapped");
        let err = acting_at(Step::Publishing, &path, b"ours", &request(&path), || {
            let status = Command::new("mount")
                .args(["--bind", "other", "rw/swapped"])
                .status()?;
            assert!(status.success());
            Ok(())
        })
        .unwrap_err();
        assert!(not_as_expected(&err), "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"other");

        // Only the file is on the small volume. The stage fits, but the write in place runs out of space.
        let path = dir.join("rw/full");
        let data = vec![b'x'; 256 * 1024];
        let err = save_named(&path, &data, &request(&path)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull, "{err}");
        let partial = fs::read(&path).unwrap();
        assert!(!partial.is_empty() && partial.len() < data.len());
        assert_eq!(partial, &data[..partial.len()]);
        let copies = dir.join("copies");
        let copy = entries(&copies)
            .into_iter()
            .find(|name| !name.ends_with(".path"))
            .unwrap();
        let copy = copies.join(copy);
        assert!(err.to_string().contains(&*crate::path::shown(&copy)), "{err}");
        assert_eq!(fs::read(copy).unwrap(), b"original");
    }

    #[test]
    fn a_file_swapped_before_a_write_in_place_is_kept() {
        let dir = scratch("swapped");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let (file, theirs) = (sub.join("file"), dir.join("theirs"));
        for (path, text) in [(&file, "the old text"), (&theirs, "theirs")] {
            fs::write(path, text).unwrap();
            // With read access denied, the first successful open must check for the swap.
            set_mode(path, 0o200);
        }
        let request = SaveRequest {
            expect: Expect::of(stat_path(&file).ok().as_ref()),
            ..with_copies(&dir)
        };
        let saved = closed(&sub, || {
            acting_at(Step::Resolved, &file, b"ours", &request, || {
                set_mode(&sub, 0o755);
                fs::rename(&theirs, &file)?;
                set_mode(&sub, 0o555);
                Ok(())
            })
        });
        assert!(not_as_expected(&saved.unwrap_err()));
        set_mode(&file, 0o600);
        assert_eq!(fs::read(&file).unwrap(), b"theirs");
    }

    #[test]
    fn a_pipe_is_replaced_and_never_opened() {
        let dir = scratch("pipe");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let pipe = sub.join("pipe");
        assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        let err = closed(&sub, || save_named(&pipe, b"x", &with_copies(&dir))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            save_named(&pipe, b"x", &with_copies(&dir)).unwrap().how,
            How::Replace
        );
        assert_eq!(fs::read(&pipe).unwrap(), b"x");
    }

    #[test]
    fn a_replacement_must_carry_everything_counted() {
        use super::super::attributes::{Kept, strategy};
        let file = Kept {
            uid: 1000,
            gid: 100,
            mode: 0o2664,
            ..Kept::default()
        };
        let with = |change: &dyn Fn(&mut Kept)| {
            let mut stage = file.clone();
            change(&mut stage);
            strategy(1, &file, &stage)
        };
        assert_eq!(with(&|_| {}), Strategy::Replace);
        assert_eq!(strategy(2, &file, &file), Strategy::InPlace(Reason::Names));
        for (what, change, reason) in [
            (
                "a file of another user's",
                &(|kept: &mut Kept| kept.uid = 1001) as &dyn Fn(&mut Kept),
                Reason::Owner,
            ),
            (
                "a group the user is not in",
                &|kept: &mut Kept| kept.gid = 1000,
                Reason::Owner,
            ),
            (
                "setgid dropped outside the group",
                &|kept: &mut Kept| kept.mode = 0o664,
                Reason::Mode,
            ),
            (
                "a file without copy-on-write",
                &|kept: &mut Kept| kept.flags = 0x80_0000,
                Reason::Flags,
            ),
        ] {
            assert_eq!(with(change), Strategy::InPlace(reason), "{what}");
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let named = |value: Option<&[u8]>| Kept {
                attributes: vec![(c"user.tag".to_owned(), value.map(<[u8]>::to_vec))],
                ..file.clone()
            };
            let one = named(Some(b"one"));
            assert_eq!(strategy(1, &one, &one), Strategy::Replace);
            for other in [named(Some(b"two")), named(None), file.clone()] {
                assert_eq!(strategy(1, &one, &other), Strategy::InPlace(Reason::Attributes));
            }
            let unreadable = named(None);
            assert_eq!(
                strategy(1, &unreadable, &unreadable),
                Strategy::InPlace(Reason::Attributes)
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_replacement_keeps_the_extended_attributes() {
        use super::super::super::xattr;
        let dir = scratch("attributes");
        let path = dir.join("file");
        fs::write(&path, "old").unwrap();
        #[cfg(target_os = "macos")]
        let names = [c"user.tag", c"com.apple.quarantine", c"com.apple.FinderInfo"];
        #[cfg(target_os = "linux")]
        let names = [c"user.tag"];
        let value = |name: &std::ffi::CStr| match name.to_bytes() {
            // Finder information is 32 bytes: a text file of TextEdit's.
            b"com.apple.FinderInfo" => b"TEXTttxt000000000000000000000000".to_vec(),
            b"com.apple.quarantine" => b"0083;5f000000;Safari;".to_vec(),
            _ => b"kept".to_vec(),
        };
        let file = File::options().read(true).write(true).open(&path).unwrap();
        for name in names {
            match xattr::set(&file, name, &value(name)) {
                Err(err) if err.raw_os_error() == Some(libc::ENOTSUP) => {
                    eprintln!("skipped: this file system has no attributes");
                    return;
                }
                result => result.unwrap(),
            }
        }
        let expected: Vec<_> = names.map(|name| xattr::value(&file, name).unwrap()).into();
        for mode in [0o640, 0o444] {
            set_mode(&path, mode);
            let saved = save_named(&path, b"new", &with_copies(&dir)).unwrap();
            assert_eq!(saved.how, How::Replace, "{mode:o}");
            let file = File::open(&path).unwrap();
            let kept: Vec<_> = names.map(|name| xattr::value(&file, name).unwrap()).into();
            assert_eq!(kept, expected, "{mode:o}");
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, mode);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_replacement_keeps_the_access_list() {
        let dir = scratch("acl");
        let chmod = |rule: &str, path: &Path| {
            let status = Command::new("/bin/chmod").arg("+a").arg(rule).arg(path).status();
            assert!(status.unwrap().success());
        };
        let list = |path: &Path| {
            let out = Command::new("/bin/ls").arg("-led").arg(path).output().unwrap();
            let text = String::from_utf8(out.stdout).unwrap();
            text.lines().skip(1).map(str::to_owned).collect::<Vec<_>>()
        };
        let (plain, listed) = (dir.join("plain"), dir.join("listed"));
        for path in [&plain, &listed] {
            fs::write(path, "old").unwrap();
        }
        chmod("everyone deny delete_child,writeextattr", &listed);
        // The replacement must shed the ACL it inherits from the directory.
        chmod("everyone allow read,file_inherit", &dir);
        let expected = list(&listed);
        assert_eq!(expected.len(), 1);
        for (path, expected) in [(&plain, Vec::new()), (&listed, expected)] {
            let saved = save_named(path, b"new", &with_copies(&dir)).unwrap();
            assert_eq!(saved.how, How::Replace, "{}", path.display());
            assert_eq!(list(path), expected);
        }
    }

    const TARGET: &str = "NED_SAVE_TEST_CHILD_TARGET";
    const STOP_AT: &str = "NED_SAVE_TEST_CHILD_STOP";

    #[test]
    #[ignore = "run by the test that kills it"]
    fn a_save_that_stops_at_a_step() {
        let target = PathBuf::from(std::env::var_os(TARGET).unwrap());
        let stop = std::env::var(STOP_AT).unwrap();
        let request = with_copies(target.parent().unwrap());
        let _ = save_hooked(&target, b"new text", &request, &Saver::current(), &mut |step| {
            if format!("{step:?}") == stop {
                println!("stopped");
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            Ok(())
        });
        panic!("the save should not end");
    }

    fn killed_at(step: Step, target: &Path) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fs::named::tests::on_unix::a_save_that_stops_at_a_step",
                "--ignored",
                "--nocapture",
            ])
            .env(TARGET, target)
            .env(STOP_AT, format!("{step:?}"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut said = Vec::new();
        while !said.windows(7).any(|w| w == b"stopped") {
            assert!(Instant::now() < deadline);
            let mut buf = [0; 256];
            let n = out.read(&mut buf).unwrap();
            assert_ne!(n, 0, "{}", String::from_utf8_lossy(&said));
            said.extend_from_slice(&buf[..n]);
        }
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_killed_save_leaves_the_old_text_somewhere() {
        let dir = scratch("killed");
        let (single, linked) = (dir.join("single"), dir.join("linked"));
        fs::write(&single, "old text").unwrap();
        killed_at(Step::Publishing, &single);
        assert_eq!(fs::read(&single).unwrap(), b"old text");
        assert!(entries(&dir).iter().any(|name| name.starts_with(".single.tmp.")));

        fs::write(&linked, "old text").unwrap();
        fs::hard_link(&linked, dir.join("twin")).unwrap();
        killed_at(Step::Copied, &linked);
        assert_eq!(fs::read(&linked).unwrap(), b"old text", "copied, not yet written");
        killed_at(Step::Written, &linked);
        assert_eq!(fs::read(&linked).unwrap(), b"new text");
        let month = Duration::from_secs(30 * 24 * 60 * 60);
        let left = super::super::super::save_copies::left(&dir.join("copies"), month).unwrap();
        assert_eq!(left.len(), 2, "one copy of each killed write in place");
        for copy in left {
            assert_eq!(fs::read(&copy.path).unwrap(), b"old text");
            assert_eq!(copy.referent, fs::canonicalize(&linked).unwrap());
            assert_eq!(fs::metadata(&copy.path).unwrap().mode() & 0o777, 0o600);
        }
        assert_eq!(fs::metadata(dir.join("copies")).unwrap().mode() & 0o777, 0o700);
    }

    #[test]
    fn a_new_file_created_in_place_is_exclusive_too() {
        let dir = scratch("direct");
        let path = dir.join("file");
        let place = Place::resolve(&path, &Saver::current(), false, false).unwrap();
        let written = create_in_place(&place, b"text", Some(0o640), Some(0o640)).unwrap();
        assert_eq!((written.how, written.stat.mode), (How::Create, 0o640));
        assert_eq!(fs::read(&path).unwrap(), b"text");
        let err = create_in_place(&place, b"other", None, None).err().unwrap();
        assert!(not_as_expected(&err), "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"text");
        for code in [libc::EPERM, libc::EINVAL, libc::ENOTSUP] {
            assert!(os::cannot_publish(&io::Error::from_raw_os_error(code)));
        }
        assert!(!os::cannot_publish(&os::already_exists()));
    }
}

#[cfg(windows)]
mod on_windows {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
    };

    use super::*;

    #[test]
    fn a_dangling_link_with_dots_gets_the_file_windows_opens() {
        let dir = scratch("dots");
        let work = dir.join("work");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(dir.join("repo\\sub")).unwrap();
        if std::os::windows::fs::symlink_dir("..\\repo\\sub", work.join("jump")).is_err() {
            eprintln!("skipped: symbolic links need Developer Mode");
            return;
        }
        for (link, text) in [("dots", "jump\\..\\notes"), ("plain", "..\\repo\\plain")] {
            let link = work.join(link);
            std::os::windows::fs::symlink_file(text, &link).unwrap();
            let saved = save_named(&link, b"text", &expecting(Expect::Absent)).unwrap();
            assert_eq!(saved.how, How::Create);
            assert_eq!(fs::read(&link).unwrap(), b"text", "{text}");
            assert_eq!(saved.referent, crate::path::canonical(&link).ok());
            assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        }
    }

    #[test]
    fn a_replacement_keeps_the_files_attributes_and_reports_them() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = scratch("hidden");
        for (i, attributes) in [
            FILE_ATTRIBUTE_HIDDEN,
            FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY,
            FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_ARCHIVE,
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.join(format!("hidden-{i}.txt"));
            File::options()
                .write(true)
                .create_new(true)
                .attributes(attributes)
                .open(&path)
                .unwrap();
            let saved = save_named(&path, b"saved", &SaveRequest::default()).unwrap();
            assert_eq!(saved.how, How::Replace);
            let disk = stat_path(&path).unwrap();
            assert!(
                disk.windows.unwrap().has(FILE_ATTRIBUTE_HIDDEN),
                "{attributes:#x}"
            );
            assert_eq!(saved.stat, disk, "{attributes:#x}");
            crate::fs::ops::set_permissions(&path, 0o644).unwrap();
        }
    }

    #[test]
    fn a_file_in_a_directory_without_room_is_written_in_place() {
        let dir = scratch("closed");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let file = sub.join("file");
        fs::write(&file, "the old text").unwrap();
        // Deny FILE_ADD_FILE on the directory alone. The file stays writable.
        let deny = |how: &str| {
            let mut cmd = std::process::Command::new("icacls.exe");
            cmd.arg(&sub).args([how, "*S-1-1-0:(WD)"]);
            let mut child = ned_base::spawn_lock::spawn(&mut cmd).unwrap();
            assert!(child.wait().unwrap().success());
        };
        deny("/deny");
        let saved = save_named(&file, b"new text", &with_copies(&dir));
        let new = save_named(&sub.join("new"), b"x", &with_copies(&dir));
        let mut cmd = std::process::Command::new("icacls.exe");
        cmd.arg(&sub).args(["/remove:d", "*S-1-1-0"]);
        ned_base::spawn_lock::spawn(&mut cmd).unwrap().wait().unwrap();
        assert_eq!(saved.unwrap().how, How::InPlace);
        assert_eq!(fs::read(&file).unwrap(), b"new text");
        assert_eq!(new.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(entries(&dir.join("copies")), [""; 0]);
    }
}
