// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the test makes its fixtures on its own thread, not on the core"
)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::future::BoxFuture;
use ned_app::assemble::{ServiceOverrides, VfsLayer};
use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{BufferId, CancelToken, ViewId};
use ned_complete::source::Candidate;
use ned_core::Editor;
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::session::doc::{BufferEntry, SessionDoc};
use ned_core::session::{record, restore};
use ned_core::view::tab;
use ned_dir::ops::{self, Item, Kind, Op};
use ned_lua::Vm;
use ned_platform::fs::{Bytes, DirEntry, EntryId, SaveRequest, SavedFile, Stat, Vfs};
use ned_platform::test_tools::move_without_links;
use ned_text::Text;
mod support;

use support::screen::asks_to_overwrite;

struct TestDir(ned_platform::test_tools::Scratch);

impl TestDir {
    fn new(name: &str) -> TestDir {
        let path = ned_platform::test_tools::Scratch::new(&format!("dir-reg-{name}")).expect("a directory");
        TestDir(path)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn file(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().expect("a parent")).expect("its directory");
        fs::write(&path, text).expect("a file");
        path
    }

    /// A file and the different name its listing shows. On a UTF-8-only volume a tab displays as '?'.
    fn file_with_lossy_name(&self, text: &str) -> (PathBuf, &'static str) {
        let path = self.0.join(ned_platform::test_tools::not_unicode("caf", ""));
        match fs::write(&path, text) {
            Err(err) if ned_platform::test_tools::invalid_name_encoding(&err) => {
                (self.file("caf\t", text), "caf?")
            }
            result => {
                result.expect("native name");
                (path, "caf�")
            }
        }
    }
}

struct RestorePermissions(PathBuf, fs::Permissions);

impl Drop for RestorePermissions {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, self.1.clone());
    }
}

fn make_read_only(path: &Path) -> RestorePermissions {
    let original = fs::metadata(path).expect("the file").permissions();
    let mut perms = original.clone();
    perms.set_readonly(true);
    fs::set_permissions(path, perms).expect("read-only");
    RestorePermissions(path.to_owned(), original)
}

fn op(kind: Kind, items: Vec<(PathBuf, PathBuf)>, overwrite: bool) -> Op {
    let items = items
        .into_iter()
        .map(|(from, to)| Item { from, to: Some(to) })
        .collect();
    Op {
        overwrite,
        ..Op::new(kind, items, None, "test".to_owned())
    }
}

fn delete_op(path: &Path) -> Op {
    let entry = ned_platform::fs::local::entry_id(path).map_err(|err| err.to_string());
    Op {
        seen: vec![entry.map(|id| (id, None))],
        ..Op::new(
            Kind::Delete,
            vec![Item {
                from: path.to_owned(),
                to: None,
            }],
            None,
            "test".to_owned(),
        )
    }
}

fn run(h: &mut Harness, op: Op) {
    h.update(|cx| ops::enqueue(cx, op));
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(20),
    )
    .expect("the operation ends");
    h.settle();
}

fn read(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

#[test]
fn failed_replacements_keep_the_file_or_directory_in_the_way() {
    let dir = TestDir::new("replace");
    let x = dir.file("x", "x\n");
    let kept = dir.file("dest/x/important.txt", "important\n");
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    for kind in [Kind::Move, Kind::Symlink, Kind::RelativeSymlink, Kind::Hardlink] {
        run(&mut h, op(kind, vec![(x.clone(), dir.path("dest/x"))], true));
        assert_eq!(
            read(&kept).as_deref(),
            Some("important\n"),
            "{kind:?} kept the directory's file"
        );
        assert_eq!(read(&x).as_deref(), Some("x\n"), "{kind:?} left x in place");
    }
    run(
        &mut h,
        op(Kind::Hardlink, vec![(dir.path("missing"), x.clone())], true),
    );
    assert_eq!(read(&x).as_deref(), Some("x\n"));
    if !ned_platform::test_tools::symlink_or_skip(&x, dir.path("probe")) {
        return;
    }
    fs::remove_dir_all(dir.path("dest/x")).expect("the directory goes");
    fs::create_dir(dir.path("dest/x")).expect("an empty directory");
    run(
        &mut h,
        op(Kind::Symlink, vec![(x.clone(), dir.path("dest/x"))], true),
    );
    assert_eq!(
        fs::read_link(dir.path("dest/x")).ok(),
        Some(x.clone()),
        "an empty directory gives way to the link"
    );
}

#[test]
fn a_directory_suffix_never_creates_a_regular_file() {
    let dir = TestDir::new("missing-directory");
    let source = dir.file("a", "source");
    let mut h = listing(&dir, 24);
    h.keys("M-x dir.create_file RET")
        .type_text("absent/")
        .keys("RET")
        .settle();
    assert!(!dir.path("absent").exists());
    h.keys("C-x C-q C-e DEL")
        .type_text("other/")
        .keys("C-c C-c")
        .settle();
    assert_eq!(read(&source).as_deref(), Some("source"));
    assert!(!dir.path("other").exists());
}

#[test]
fn creating_a_file_refuses_a_dangling_link() {
    let dir = TestDir::new("create-link");
    let target = dir.path("missing");
    let link = dir.path("dangling");
    if !ned_platform::test_tools::symlink_or_skip(&target, &link) {
        return;
    }
    let mut h = listing(&dir, 24);
    h.keys("M-x dir.create_file RET")
        .type_text("dangling")
        .keys("RET")
        .settle();
    assert_eq!(fs::read_link(&link).expect("still a link"), target);
    assert!(!target.exists());
    assert!(h.buffer("Messages").contains("already exists"), "{}", h.screen());
}

fn process_listing(dir: &TestDir) -> (Harness, String) {
    listing_with_services(dir, ned_app::headless::ext::proc::services())
}

fn listing_with_services(dir: &TestDir, services: ServiceOverrides) -> (Harness, String) {
    let mut h = Harness::new(HarnessOpts {
        services,
        ..HarnessOpts::default()
    })
    .expect("process harness");
    let buf = h
        .update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("")))
        .expect("listing");
    h.settle();
    let name = h.update(|cx| cx.editor().buffers.get(buf).expect("listing").name().to_string());
    (h, name)
}

#[test]
fn an_archive_cannot_replace_its_input() {
    let dir = TestDir::new("archive-overlap");
    let file = dir.file("a.tar.gz", "input");
    let (mut h, _) = process_listing(&dir);
    h.keys("M-x dir.compress_to RET")
        .type_text("a.tar.gz")
        .keys("RET")
        .settle();
    assert!(messages(&h).contains("into itself"), "{}", h.screen());
    assert_eq!(read(&file).as_deref(), Some("input"));
}

#[test]
fn packing_a_dangling_link_stores_the_link_itself() {
    if !ned_platform::test_tools::unix_only("Uses tar and gzip") {
        return;
    }

    let dir = TestDir::new("archive-dangling");
    let link = dir.path("link.tar.gz");
    if !ned_platform::test_tools::symlink_or_skip("missing", &link)
        || !ned_platform::test_tools::symlink_or_skip(".", dir.path("alias"))
    {
        return;
    }

    let (mut h, _) = process_listing(&dir);
    scroll(&mut h, 1, "link.tar.gz -> missing");
    h.keys("M-x dir.compress_to RET")
        .type_text("alias/link.tar.gz")
        .keys("RET")
        .settle();
    assert!(messages(&h).contains("into itself"), "{}", messages(&h));

    h.keys("M-x dir.compress_to RET")
        .type_text("backup.tar.gz")
        .keys("RET");
    wait_for_unpack(&mut h);
    assert!(messages(&h).contains("Archived into"), "{}", messages(&h));

    let file = fs::File::open(dir.path("backup.tar.gz")).expect("archive");
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let member = tar
        .entries()
        .expect("members")
        .map(|entry| entry.expect("entry"))
        .find(|entry| entry.path().expect("name").as_ref() == Path::new("link.tar.gz"))
        .expect("archived link");
    assert_eq!(
        member.link_name().expect("target").as_deref(),
        Some(Path::new("missing"))
    );
    assert_eq!(fs::read_link(link).expect("original link"), Path::new("missing"));
}

#[test]
fn a_new_archive_is_published_without_exclusive_renames_or_hard_links() {
    if !ned_platform::test_tools::unix_only("Uses tar and gzip") {
        return;
    }
    let dir = TestDir::new("archive-rename");
    let input = dir.file("input.txt", "contents");
    let mut services = ned_app::headless::ext::proc::services();
    services.vfs = Some(move_layer(move_without_links));
    let (mut h, _) = listing_with_services(&dir, services);
    h.keys("M-x dir.compress_to RET")
        .type_text("new.tar.gz")
        .keys("RET");
    h.wait_for(
        |h| {
            let log = messages(h);
            log.contains("Archived into") || log.contains("failed")
        },
        Duration::from_secs(10),
    )
    .expect("archive job ended");
    h.settle();
    let path = dir.path("new.tar.gz");
    assert!(messages(&h).contains("Archived into"), "{}", messages(&h));
    assert_archived(&path, &input);
    assert_eq!(read(&input).as_deref(), Some("contents"));
    assert_eq!(fs::read_dir(&dir.0).expect("listing").count(), 2);
}

fn fail_compressor(dir: &TestDir, h: &mut Harness, tool: &str) {
    let broken = dir.file(
        "failing-shell",
        &format!("#!/bin/sh\nline=$2; shift 2\nexec /bin/sh -c \"{tool}() {{ echo partial; return 1; }}; $line\" \"$@\"\n"),
    );
    ned_platform::test_tools::set_mode(&broken, 0o755).expect("executable");
    h.update(|cx| cx.services().env.set_program("sh", Some(broken.into_os_string())));
}

#[test]
fn a_failed_tar_cannot_publish_an_empty_archive() {
    if !ned_platform::test_tools::unix_only("Uses tar and gzip") {
        return;
    }
    let dir = TestDir::new("archive-failure");
    let file = dir.file("-a.txt", "input");
    let existing = dir.file("backup.tar.gz", "precious");
    let (mut h, _) = process_listing(&dir);
    h.keys("M-x dir.compress_to RET")
        .type_text("backup.tar.gz")
        .keys("RET")
        .settle();
    assert!(
        h.screen().contains("overwrite") || h.screen().contains("Overwrite"),
        "{}",
        h.screen()
    );
    fail_compressor(&dir, &mut h, "tar");
    h.keys("y");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("failed");
    assert_eq!(read(&existing).as_deref(), Some("precious"));
    assert!(messages(&h).contains("failed"), "{}", messages(&h));
    h.update(|cx| cx.services().env.set_program("sh", None));
    assert_eq!(read(&file).as_deref(), Some("input"));
    h.keys("g").settle();
    h.keys("M-x dir.compress_to RET")
        .type_text("backup.tar.gz")
        .keys("RET")
        .settle();
    h.keys("y");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("archived");
    assert_archived(&existing, &file);
}

fn assert_archived(path: &Path, file: &Path) {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
        fs::File::open(path).expect("archive"),
    ));
    // macOS tar can include an AppleDouble metadata entry beside the file.
    let name = file.file_name().expect("file name");
    let mut metadata = std::ffi::OsString::from("._");
    metadata.push(name);
    let mut files = 0;
    for member in archive.entries().expect("members") {
        let member = member.expect("member");
        let path = member.path().expect("path");
        if path.file_name() == Some(metadata.as_os_str()) {
            continue;
        }
        assert_eq!(path.file_name(), Some(name));
        assert_eq!(
            io::read_to_string(member).expect("contents"),
            read(file).expect("input")
        );
        files += 1;
    }
    assert_eq!(files, 1, "one copy of the input");
}

fn record_shell_args(dir: &TestDir, h: &mut Harness) {
    let sh = dir.file(
        "record-sh",
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\nexec /bin/sh \"$@\"\n",
    );
    ned_platform::test_tools::set_mode(&sh, 0o755).expect("executable");
    h.update(|cx| cx.services().env.set_program("sh", Some(sh.into_os_string())));
}

fn wait_for_unpack(h: &mut Harness) {
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("extraction ended");
    h.settle();
}

fn wait_for_overwrite(h: &mut Harness) {
    h.wait_for(|h| asks_to_overwrite(&h.screen()), Duration::from_secs(10))
        .expect("overwrite question");
}

#[test]
fn unpacking_a_compressed_tar_preserves_links_modes_and_dates() {
    if !ned_platform::test_tools::unix_only("Checks Unix directory permissions and tar hard links") {
        return;
    }
    let dir = TestDir::new("unpack-links");
    let file = fs::File::create(dir.path("pack.tgz")).expect("archive");
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(file, flate2::Compression::fast()));
    let stamp = 1_700_000_000;
    let header = |kind, mode, size| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_mode(mode);
        h.set_mtime(stamp);
        h.set_size(size);
        h
    };
    tar.append_data(
        &mut header(tar::EntryType::Directory, 0o555, 0),
        "pkg/",
        io::empty(),
    )
    .expect("directory");
    tar.append_data(&mut header(tar::EntryType::Regular, 0o600, 1), "pkg/a", &b"x"[..])
        .expect("file");
    tar.append_link(&mut header(tar::EntryType::Link, 0o600, 0), "pkg/b", "pkg/a")
        .expect("link");
    tar.into_inner().expect("tar").finish().expect("gzip");
    let (mut h, _) = process_listing(&dir);
    h.keys("M-x dir.compress RET");
    wait_for_unpack(&mut h);
    assert_eq!(
        ned_platform::test_tools::mode(&dir.path("pkg")).expect("mode"),
        Some(0o555 & !ned_platform::umask())
    );
    for name in ["pkg", "pkg/a"] {
        let modified = fs::metadata(dir.path(name))
            .expect("entry")
            .modified()
            .expect("time");
        assert_eq!(modified, SystemTime::UNIX_EPOCH + Duration::from_secs(stamp));
    }
    ned_platform::test_tools::set_mode(&dir.path("pkg"), 0o700).expect("writable destination");
    fs::write(dir.path("pkg/a"), "edited").expect("edit");
    assert_eq!(read(&dir.path("pkg/b")).as_deref(), Some("edited"));

    scroll(&mut h, 1, "pack.tgz");
    h.keys("M-x dir.compress RET");
    wait_for_overwrite(&mut h);
    h.keys("y");
    wait_for_unpack(&mut h);
    for name in ["pkg/a", "pkg/b"] {
        assert_eq!(read(&dir.path(name)).as_deref(), Some("x"), "{}", messages(&h));
    }
    fs::write(dir.path("pkg/b"), "again").expect("edit");
    assert_eq!(read(&dir.path("pkg/a")).as_deref(), Some("again"));
    assert_eq!(
        ned_platform::test_tools::mode(&dir.path("pkg")).expect("mode"),
        Some(0o700)
    );
    assert_eq!(
        fs::read_dir(&dir.0).expect("listing").count(),
        2,
        "no private tree left"
    );
}

#[test]
fn unpacking_skips_fifos_in_both_merged_and_new_directories() {
    if !ned_platform::test_tools::unix_only("Unix tar can create named pipes") {
        return;
    }
    let dir = TestDir::new("unpack-fifo");
    let file = fs::File::create(dir.path("pack.tgz")).expect("archive");
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(file, flate2::Compression::fast()));
    for name in ["events", "pkg/events", "pkg/notes"] {
        let mut header = tar::Header::new_gnu();
        if name.ends_with("events") {
            header.set_entry_type(tar::EntryType::Fifo);
        }
        header.set_mode(0o600);
        header.set_size(0);
        header.set_mtime(1_700_000_000);
        tar.append_data(&mut header, name, io::empty()).expect("member");
    }
    tar.into_inner().expect("tar").finish().expect("gzip");
    let events = dir.file("events", "keep");
    let (mut h, _) = process_listing(&dir);
    scroll(&mut h, 1, "pack.tgz");
    h.keys("M-x dir.compress RET");
    wait_for_unpack(&mut h);
    assert!(events.is_file());
    assert_eq!(read(&events).as_deref(), Some("keep"));
    assert!(!dir.path("pkg/events").exists());
    assert!(dir.path("pkg/notes").is_file());
}

#[test]
fn a_whole_tar_xz_needs_no_bsdtar_or_member_arguments() {
    if !ned_platform::test_tools::unix_only("Uses a stand-in tar shell script") {
        return;
    }
    let dir = TestDir::new("unpack-xz");
    dir.file("a.tar.xz", "archive");
    let tar = dir.file(
        "stand-in",
        "#!/bin/sh\n[ $# = 2 ] && [ \"$1\" = -xkf ] && [ -f \"$2\" ] && mkdir pkg && printf data > pkg/file\n",
    );
    ned_platform::test_tools::set_mode(&tar, 0o755).expect("executable");
    let (mut h, _) = process_listing(&dir);
    h.update(|cx| cx.services().env.set_program("tar", Some(tar.into_os_string())));
    scroll(&mut h, 1, "a.tar.xz");
    h.keys("M-x dir.compress RET");
    wait_for_unpack(&mut h);
    assert_eq!(read(&dir.path("pkg/file")).as_deref(), Some("data"));
}

fn zip_files(path: &Path, names: &[&str]) {
    use std::io::Write;

    let file = fs::File::create(path).expect("archive");
    let mut zip = zip::ZipWriter::new(file);
    for &name in names {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .expect("member");
        zip.write_all(b"archived").expect("data");
    }
    zip.finish().expect("zip");
}

#[test]
fn a_refused_archive_with_no_other_members_is_skipped() {
    let dir = TestDir::new("unpack-skip");
    zip_files(&dir.path("pack.zip"), &["a"]);
    let kept = dir.file("pack/a", "keep");
    let mut h = listing(&dir, 24);
    scroll(&mut h, 1, "pack.zip");
    h.keys("M-x dir.compress RET").settle();
    assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
    h.keys("n").settle();
    assert_eq!(read(&kept).as_deref(), Some("keep"));
    assert!(messages(&h).contains("0 files, 1 skipped"), "{}", messages(&h));
}

#[test]
fn declining_an_archive_member_blocks_queued_deletion_even_if_others_unpack() {
    for partial in [false, true] {
        let dir = TestDir::new("unpack-delete");
        let archive = dir.path("pack.zip");
        zip_files(&archive, if partial { &["a", "b"] } else { &["a"] });
        let kept = dir.file("pack/a", "keep");
        let mut h = listing(&dir, 24);
        scroll(&mut h, 1, "pack.zip");
        h.keys("M-x dir.compress RET");
        wait_for_overwrite(&mut h);
        let delete = delete_op(&archive);
        h.update(|cx| ops::enqueue(cx, delete));
        h.keys("n");
        wait_for_unpack(&mut h);
        assert_eq!(read(&kept).as_deref(), Some("keep"));
        assert_eq!(
            read(&dir.path("pack/b")).as_deref(),
            partial.then_some("archived")
        );
        assert!(archive.exists(), "{}", messages(&h));
        assert!(messages(&h).contains("Cancelled test"), "{}", messages(&h));
    }
}

#[test]
fn omit_uses_new_rules_without_toggling_again() {
    let dir = TestDir::new("omit-rules");
    dir.file("a.o", "");
    dir.file("b.txt", "");
    let mut h = listing(&dir, 24);
    h.keys("M-x dir.omit_mode RET").settle();
    assert!(messages(&h).contains("Omitted 1 line"), "{}", messages(&h));
    assert!(listed(&h, "a.o").is_none());
    eval(&mut h, r#"ned.opt.dir.omit_extensions = { ".txt" }"#);
    h.keys("g").settle();
    assert!(listed(&h, "a.o").is_some());
    assert!(listed(&h, "b.txt").is_none());
}

#[test]
fn unpacking_zip_asks_before_replacing_members_and_leaves_late_arrivals_alone() {
    for (answer, replace) in [("n", false), ("y", false), ("y", true)] {
        let dir = TestDir::new("unpack");
        zip_files(&dir.path("pack.zip"), &["notes.txt", "late.txt"]);
        let notes = dir.file("pack/notes.txt", "newer");
        let (mut h, _) = process_listing(&dir);
        scroll(&mut h, 1, "pack.zip");
        h.keys("M-x dir.compress RET");
        wait_for_overwrite(&mut h);
        if replace {
            fs::rename(&notes, dir.path("previous")).expect("move approved entry aside");
            dir.file("pack/notes.txt", "replacement");
        }
        let late = dir.file("pack/late.txt", "late");
        h.keys(answer);
        wait_for_unpack(&mut h);
        assert_eq!(
            read(&notes).as_deref(),
            Some(if replace {
                "replacement"
            } else if answer == "y" {
                "archived"
            } else {
                "newer"
            })
        );
        assert_eq!(read(&late).as_deref(), Some("late"));
    }
}

#[test]
fn unpacking_a_zip_keeps_a_links_exact_target_or_leaves_the_destination_alone() {
    if !ned_platform::test_tools::unix_only("Uses Unix symbolic links") {
        return;
    }

    for target in ["note", "note/./", "note\0other"] {
        let dir = TestDir::new("unpack-zip-link");
        let mut zip = zip::ZipWriter::new(fs::File::create(dir.path("pack.zip")).expect("zip"));
        let options = zip::write::SimpleFileOptions::default().system(zip::System::Unix);
        zip.add_symlink("link", target, options).expect("link");
        zip.finish().expect("archive");

        let (mut h, _) = process_listing(&dir);
        h.keys("M-x dir.compress RET");
        wait_for_unpack(&mut h);

        let link = dir.path("pack/link");
        if target.contains('\0') {
            assert!(messages(&h).contains("failed"), "{}", messages(&h));
            assert!(fs::symlink_metadata(link).is_err());
        } else {
            let stored = fs::read_link(link).expect("extracted link");
            assert_eq!(stored.as_os_str(), target);
        }
    }
}

#[test]
fn whole_zip_extraction_uses_the_last_normalized_name_and_ignores_preview_programs() {
    use std::io::Write;

    for first in [None, Some("notes"), Some("NOTES")] {
        let dir = TestDir::new("unpack-zip-names");
        let mut zip = zip::ZipWriter::new(fs::File::create(dir.path("pack.zip")).expect("zip"));
        let options = zip::write::SimpleFileOptions::default();
        if let Some(name) = first {
            zip.start_file(name, options).expect("member");
            zip.write_all(b"first").expect("first data");
        }
        zip.start_file("./notes", options).expect("member");
        zip.write_all(b"last").expect("last data");
        zip.finish().expect("archive");
        let notes = dir.file("pack/notes", "old");
        let (mut h, _) = process_listing(&dir);
        if !ned_platform::RUNNING_ON_WINDOWS {
            let recorder = dir.file(
                "list-only",
                "#!/bin/sh\n[ \"$1\" = -tf ] || : > \"$0.used\"\nprintf 'notes\\n'\n",
            );
            ned_platform::test_tools::set_mode(&recorder, 0o755).expect("executable");
            eval(
                &mut h,
                &format!("ned.opt.dir.archive_program = [[{}]]", recorder.display()),
            );
        }
        scroll(&mut h, 1, "pack.zip");
        let collision = first == Some("NOTES") && dir.path("pack/NOTES").exists();
        h.keys("M-x dir.compress RET");
        if !collision {
            wait_for_overwrite(&mut h);
            h.keys("y");
        }
        wait_for_unpack(&mut h);
        assert!(!dir.path("list-only.used").exists());
        assert_eq!(
            read(&notes).as_deref(),
            Some(if collision { "old" } else { "last" }),
            "{}",
            messages(&h)
        );
        if first == Some("NOTES") && !collision {
            assert_eq!(read(&dir.path("pack/NOTES")).as_deref(), Some("first"));
        }
    }
}

#[test]
fn compression_passes_dashes_and_percent_signs_in_both_file_names() {
    if !ned_platform::test_tools::unix_only("Uses gzip and a shell script") {
        return;
    }
    let dir = TestDir::new("file-operands");
    let input = dir.file("-x%i %o.tar", "input");
    let time = std::time::UNIX_EPOCH + Duration::from_secs(981_158_400);
    ned_platform::test_tools::set_modified(&input, time).expect("original date");
    let (mut h, _) = process_listing(&dir);
    record_shell_args(&dir, &mut h);
    h.keys("M-x dir.compress RET");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("job ended");
    assert!(dir.path("-x%i %o.tgz").is_file(), "{}", messages(&h));
    let output = fs::metadata(dir.path("-x%i %o.tgz")).expect("compressed file");
    assert_eq!(output.modified().expect("date"), time);
    let args = read(&dir.path("record-sh.args")).expect("shell arguments");
    let args: Vec<_> = args.lines().collect();
    assert_eq!(
        &args[..4],
        &["-c", r#"gzip -9c "$1" > "$2""#, "sh", "./-x%i %o.tar"]
    );
    assert!(Path::new(args[4]).ends_with("-x%i %o.tgz"));
    assert_ne!(Path::new(args[4]), dir.path("-x%i %o.tgz"));
}

#[test]
fn archive_passes_a_leading_dash_and_percent_signs_as_literal_operands() {
    if !ned_platform::test_tools::unix_only("Uses tar, gzip and a shell script") {
        return;
    }
    let dir = TestDir::new("archive-operands");
    let input = dir.file("-x", "input");
    let (mut h, _) = process_listing(&dir);
    record_shell_args(&dir, &mut h);
    let output = "-out%i %o.tar.gz";
    h.keys("M-x dir.compress_to RET").type_text(output).keys("RET");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("job ended");
    let args = read(&dir.path("record-sh.args")).expect("shell arguments");
    let args: Vec<_> = args.lines().collect();
    assert_eq!(args.len(), 5, "{args:?}");
    assert!(args[1].contains("tar -cf - --null -T -"));
    assert!(Path::new(args[3]).ends_with(output));
    assert_archived(&dir.path(output), &input);
}

#[test]
fn compression_cannot_overwrite_an_archive_selected_for_expansion() {
    let dir = TestDir::new("compress-selection");
    let source = dir.file("report", "source");
    let archive = dir.file("report.gz", "old backup");
    let mut h = listing(&dir, 24);
    h.keys("t M-x dir.compress RET y").settle();
    assert!(messages(&h).contains("another selected source"), "{}", h.screen());
    assert_eq!(read(&source).as_deref(), Some("source"));
    assert_eq!(read(&archive).as_deref(), Some("old backup"));
}

#[test]
fn unpacking_cannot_replace_another_input_or_output_of_the_same_compression() {
    if !ned_platform::test_tools::unix_only("Uses gzip and tar") {
        return;
    }
    // Exercise the input, its still-vacant output, and the only copy left after gzip.
    for (name, member) in [
        ("a.tgz", "report"),
        ("a.tgz", "report.gz"),
        ("a.tgz", "report.gz/child"),
        ("z.tgz", "report.gz"),
        ("z.tgz", "sub/report.gz"),
    ] {
        let dir = TestDir::new("unpack-compression");
        let nested = member.starts_with("sub/");
        let report = dir.file(if nested { "sub/report" } else { "report" }, "original");
        let file = fs::File::create(dir.path(name)).expect("archive");
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(file, flate2::Compression::fast()));
        for path in ["other", member] {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o600);
            header.set_size(1);
            header.set_mtime(1_700_000_000);
            tar.append_data(&mut header, path, &b"x"[..]).expect("member");
        }
        tar.into_inner().expect("tar").finish().expect("gzip");
        let (mut h, _) = process_listing(&dir);
        if nested {
            scroll(&mut h, 1, "sub");
            h.keys("TAB").settle();
            scroll(&mut h, 1, "report");
            h.keys("m").settle();
            scroll(&mut h, 1, name);
            h.keys("m").settle();
        } else {
            h.keys("t").settle();
        }
        h.keys("M-x dir.compress RET y");
        wait_for_unpack(&mut h);
        assert!(
            messages(&h).contains("another input or output"),
            "{}",
            messages(&h)
        );
        assert!(!dir.path("other").exists(), "no partial unpack");
        assert!(!report.exists(), "{}", messages(&h));
        let backup = fs::File::open(report.with_extension("gz")).expect("backup");
        assert_eq!(
            io::read_to_string(flate2::read::GzDecoder::new(backup)).expect("contents"),
            "original"
        );
    }
}

#[test]
fn a_failed_gzip_keeps_both_the_input_and_the_previous_backup() {
    if !ned_platform::test_tools::unix_only("Uses a shell script") {
        return;
    }
    let dir = TestDir::new("gzip-failed");
    let input = dir.file("report.tar", "input");
    let backup = dir.file("report.tgz", "precious");
    let (mut h, _) = process_listing(&dir);
    h.keys("M-x dir.compress RET").settle();
    fail_compressor(&dir, &mut h, "gzip");
    h.keys("y");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("compression ended");
    assert!(messages(&h).contains("failed"), "{}", messages(&h));
    assert_eq!(read(&input).as_deref(), Some("input"));
    assert_eq!(read(&backup).as_deref(), Some("precious"));
}

/// Change a file after gzip has read its input but before ned can publish the output.
fn expect_gzip_failure_after(dir: &TestDir, change: &str) {
    let (mut h, _) = process_listing(dir);
    h.keys("M-x dir.compress RET").settle();
    let shell = dir.file(
        "replace-sh",
        &format!("#!/bin/sh\nset -e\n/bin/sh \"$@\"\n{change}\n"),
    );
    ned_platform::test_tools::set_mode(&shell, 0o755).expect("executable");
    h.update(|cx| cx.services().env.set_program("sh", Some(shell.into_os_string())));
    h.keys("y");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("compression ended");
    assert!(messages(&h).contains("failed"), "{}", messages(&h));
}

#[test]
fn gzip_cannot_replace_a_backup_changed_during_the_job() {
    if !ned_platform::test_tools::unix_only("Uses gzip and a shell script") {
        return;
    }
    let dir = TestDir::new("gzip-changed");
    let input = dir.file("report", "input");
    let backup = dir.file("report.gz", "old");
    expect_gzip_failure_after(&dir, "mv report.gz previous && printf replacement > report.gz");
    assert_eq!(read(&dir.path("previous")).as_deref(), Some("old"));
    assert_eq!(read(&backup).as_deref(), Some("replacement"));
    assert_eq!(read(&input).as_deref(), Some("input"));
}

#[test]
fn gzip_keeps_the_backup_and_an_input_rewritten_with_its_original_size_and_mtime() {
    if !ned_platform::test_tools::unix_only("Uses gzip and Unix ctime") {
        return;
    }
    let dir = TestDir::new("gzip-rewritten");
    let input = dir.file("report", "input");
    let backup = dir.file("report.gz", "old");
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    ned_platform::test_tools::set_modified(&input, mtime).expect("original date");
    expect_gzip_failure_after(
        &dir,
        "touch -r report stamp\nprintf newer > report\ntouch -r stamp report",
    );
    assert_eq!(read(&input).as_deref(), Some("newer"));
    assert_eq!(
        fs::metadata(&input).expect("input").modified().expect("date"),
        mtime
    );
    assert_eq!(read(&backup).as_deref(), Some("old"));
}

#[test]
fn gzip_removes_the_checked_input_under_an_expanded_directory_link() {
    if !ned_platform::test_tools::unix_only("Uses gzip") {
        return;
    }
    let dir = TestDir::new("gzip-link");
    let input = dir.file("real/report", "input");
    if !ned_platform::test_tools::symlink_or_skip("real", dir.path("alias")) {
        return;
    }
    let (mut h, _) = process_listing(&dir);
    scroll(&mut h, 1, "alias -> real");
    h.keys("TAB").settle();
    scroll(&mut h, 1, "report");
    h.keys("M-x dir.compress RET");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("compression ended");
    assert!(!input.exists(), "{}", messages(&h));
    let backup = fs::File::open(dir.path("real/report.gz")).expect("backup");
    assert_eq!(
        io::read_to_string(flate2::read::GzDecoder::new(backup)).expect("contents"),
        "input"
    );
}

#[test]
fn directory_compression_keeps_the_backup_if_the_input_disappears_or_tar_fails() {
    if !ned_platform::test_tools::unix_only("Uses tar and gzip") {
        return;
    }
    for removed in [false, true] {
        let dir = TestDir::new("compress-failed");
        let source = dir.path("src");
        fs::create_dir(&source).expect("source");
        let backup = dir.file("src.tar.gz", "precious");
        let (mut h, _) = process_listing(&dir);
        h.keys("M-x dir.compress RET").settle();
        assert!(
            h.buffer("Minibuf-1").contains("Really compress?"),
            "{}",
            h.screen()
        );
        if removed {
            fs::remove_dir(&source).expect("remove source");
        } else {
            fail_compressor(&dir, &mut h, "tar");
        }
        h.keys("y");
        h.wait_for(
            |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
            Duration::from_secs(10),
        )
        .expect("compression ended");
        assert_eq!(read(&backup).as_deref(), Some("precious"));
        assert!(messages(&h).contains("failed"), "{}", messages(&h));
    }
}

#[test]
fn an_archive_inside_a_directory_alias_is_refused_before_staging() {
    let dir = TestDir::new("archive-alias");
    dir.file("src/file", "input");
    if !ned_platform::test_tools::symlink_or_skip(dir.path("src"), dir.path("alias")) {
        return;
    }
    zip_files(&dir.path("alias.zip"), &["a"]);
    let (mut h, _) = process_listing(&dir);
    for existing in [false, true] {
        if existing {
            dir.file("src/backup.tar.gz", "old");
        }
        scroll(&mut h, 1, "src");
        h.keys("M-x dir.compress_to RET")
            .type_text("alias/backup.tar.gz")
            .keys("RET")
            .settle();
        assert!(messages(&h).contains("into itself"), "{}", h.screen());
        assert_eq!(
            read(&dir.path("src/backup.tar.gz")).as_deref(),
            existing.then_some("old")
        );
        assert_eq!(
            fs::read_dir(dir.path("src")).expect("source listing").count(),
            1 + usize::from(existing)
        );
    }
    scroll(&mut h, 1, "alias.zip");
    h.keys("M-x dir.compress RET");
    wait_for_unpack(&mut h);
    assert!(messages(&h).contains("failed"), "{}", messages(&h));
    assert!(!dir.path("src/a").try_exists().expect("check outside the archive"));
}

#[test]
fn compression_keeps_native_names_distinct_from_their_display_text() {
    if !ned_platform::test_tools::unix_only("Uses gzip and tar") {
        return;
    }
    let dir = TestDir::new("native-compression");
    let (native, display) = dir.file_with_lossy_name("chosen");
    let (mut h, _) = process_listing(&dir);
    let other = dir.file(display, "unchosen");
    h.keys("M-x dir.compress_to RET")
        .type_text("backup.tar.gz")
        .keys("RET");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("compression ended");
    assert_archived(&dir.path("backup.tar.gz"), &native);
    fs::remove_file(&native).expect("remove the archived input");
    h.keys("g").settle();
    scroll(&mut h, 1, "backup.tar.gz");
    h.keys("M-x dir.compress RET");
    wait_for_unpack(&mut h);
    assert_eq!(read(&native).as_deref(), Some("chosen"), "{}", messages(&h));
    assert_eq!(read(&other).as_deref(), Some("unchosen"));
    fs::remove_file(dir.path("backup.tar.gz")).expect("archive");
    fs::remove_file(&other).expect("other");
    h.keys("g").settle();
    dir.file(display, "unchosen");
    h.keys("M-x dir.compress RET");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("compression ended");
    assert_eq!(read(&other).as_deref(), Some("unchosen"));
    assert!(native.with_extension("gz").is_file(), "{}", messages(&h));
    assert!(!other.with_extension("gz").exists());
}

#[test]
fn a_change_of_type_does_not_switch_the_confirmed_compression_command() {
    if !ned_platform::test_tools::unix_only("Uses gzip") {
        return;
    }
    let dir = TestDir::new("compress-step");
    let input = dir.file("a", "input");
    dir.file("a.gz", "result");
    let (mut h, _) = process_listing(&dir);
    h.keys("M-x dir.compress RET").settle();
    // The full path can wrap the question anywhere. screen() trims spaces at row ends.
    let prompt = h.snapshot().frames[0].echo.own_prompt().map(|view| &view.content);
    let Some(ned_display::ViewContent::Text(text)) = prompt else {
        panic!("expected the compression prompt\n{}", h.screen());
    };
    let question: String = text.rows.iter().map(|row| row.text.as_ref()).collect();
    assert!(
        question.contains("a.gz already exists.  Really compress?"),
        "{}",
        h.screen()
    );
    fs::remove_file(&input).expect("file removed");
    fs::create_dir(&input).expect("now a directory");
    h.keys("y");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(10),
    )
    .expect("job ended");
    assert!(!dir.path("a.tar.gz").exists());
    assert!(messages(&h).contains("failed"), "{}", messages(&h));
}

#[test]
fn regexp_rename_cannot_escape_the_listed_directory() {
    let dir = TestDir::new("rename-path");
    let original = dir.file("source", "data");
    let mut h = listing(&dir, 24);
    h.keys("M-x dir.rename_regexp RET")
        .type_text("source")
        .keys("RET")
        .type_text("../outside")
        .keys("RET")
        .settle();
    assert!(messages(&h).contains("Rename: 0 files renamed"), "{}", h.screen());
    assert_eq!(read(&original).as_deref(), Some("data"));
}

#[test]
fn overwrite_all_cannot_replace_a_file_moved_in_the_same_operation() {
    let dir = TestDir::new("move-same-name");
    let first = dir.file("a/README.md", "first");
    let second = dir.file("b/README.md", "second");
    let lower = dir.file("c/readme.md", "third");
    let other = dir.file("c/other", "other");
    let target = dir.file("to/README.md", "old");
    dir.file("to/Other", "old");
    let mut h = case_insensitive_listing(&dir, false);
    let items = vec![
        (first.clone(), target.clone()),
        (second.clone(), target.clone()),
        (lower.clone(), dir.path("to/readme.md")),
        (other, dir.path("to/other")),
    ];
    run(&mut h, op(Kind::Move, items, true));
    assert!(!first.exists());
    assert_eq!(read(&target).as_deref(), Some("first"));
    assert_eq!(read(&second).as_deref(), Some("second"));
    assert_eq!(read(&lower).as_deref(), Some("third"));
    assert_eq!(read(&dir.path("to/other")).as_deref(), Some("other"));
    assert!(messages(&h).contains("Move: 2 of 4 failed"), "{}", messages(&h));
}

#[test]
fn a_move_to_a_unicode_alias_of_a_new_destination_keeps_both_files() {
    for ids in [true, false] {
        let dir = TestDir::new("move-unicode");
        let first = dir.file("a/caf\u{e9}", "first");
        let second = dir.file("b/cafe\u{301}", "second");
        fs::create_dir(dir.path("to")).expect("empty destination");
        let mut h = case_insensitive_listing(&dir, ids);
        let target = dir.path("to/caf\u{e9}");
        let items = vec![
            (first, target.clone()),
            (second.clone(), dir.path("to/cafe\u{301}")),
        ];
        run(&mut h, op(Kind::Move, items, true));
        assert_eq!(read(&target).as_deref(), Some("first"));
        assert_eq!(read(&second).as_deref(), Some("second"));
        assert!(
            messages(&h).contains("another moved file has this name"),
            "{}",
            messages(&h)
        );
    }
}

#[test]
fn a_failed_lookup_of_a_moved_file_cannot_authorize_an_overwrite() {
    let dir = TestDir::new("move-lookup");
    let first = dir.file("a/UNCERTAIN", "first");
    let second = dir.file("b/uncertain", "second");
    fs::create_dir(dir.path("to")).expect("empty destination");
    let target = dir.path("to/UNCERTAIN");
    let mut h = case_insensitive_listing(&dir, true);
    let items = vec![
        (first, target.clone()),
        (second.clone(), dir.path("to/uncertain")),
    ];
    run(&mut h, op(Kind::Move, items, true));
    assert_eq!(read(&target).as_deref(), Some("first"));
    assert_eq!(read(&second).as_deref(), Some("second"));
    assert!(messages(&h).contains("lookup failed"), "{}", messages(&h));
}

#[test]
fn a_move_can_still_replace_a_distinct_hard_link_to_an_earlier_destination() {
    let dir = TestDir::new("move-hard-link");
    let first = dir.file("a/shared", "first");
    let second = dir.file("b/other", "second");
    fs::create_dir(dir.path("to")).expect("destination");
    let other = dir.path("to/other");
    fs::hard_link(&first, &other).expect("another name");
    let mut h = listing(&dir, 24);
    let items = vec![(first, dir.path("to/shared")), (second, other.clone())];
    run(&mut h, op(Kind::Move, items, true));
    assert_eq!(read(&dir.path("to/shared")).as_deref(), Some("first"));
    assert_eq!(read(&other).as_deref(), Some("second"));
}

#[test]
fn a_directory_moved_onto_itself_stays_whole() {
    let dir = TestDir::new("onto-itself");
    let data = dir.file("keep/data.txt", "precious\n");
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let keep = dir.path("keep");
    run(&mut h, op(Kind::Move, vec![(keep.clone(), keep.clone())], true));
    run(&mut h, op(Kind::Copy, vec![(keep.clone(), keep)], true));
    assert_eq!(
        read(&data).as_deref(),
        Some("precious\n"),
        "keep and its file stay"
    );
    assert!(
        h.buffer("Messages").contains("Copied 0 files, 1 skipped"),
        "the operations say they skipped it: {}",
        h.buffer("Messages")
    );
}

fn case_insensitive_listing(dir: &TestDir, ids: bool) -> Harness {
    struct CaseInsensitive {
        inner: Arc<dyn Vfs>,
        ids: bool,
    }
    fn stored(path: &Path) -> PathBuf {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return path.to_owned();
        };
        let parent = if parent.is_dir() {
            parent.to_owned()
        } else {
            stored(parent)
        };
        fs::read_dir(&parent)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .find(|entry| {
                let fold = |s: &std::ffi::OsStr| s.to_string_lossy().replace("e\u{301}", "\u{e9}");
                fold(&entry.file_name()).eq_ignore_ascii_case(&fold(name))
            })
            .map_or_else(|| parent.join(name), |entry| entry.path())
    }
    impl Vfs for CaseInsensitive {
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.inner.read(&stored(path))
        }
        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            // The earlier spelling fails to resolve while the new one still sees the file.
            if path.ends_with("to/UNCERTAIN") {
                return Box::pin(std::future::ready(Err(io::Error::other("lookup failed"))));
            }
            let stat = self.inner.stat(&stored(path));
            Box::pin(async move {
                let mut stat = stat.await?;
                if !self.ids {
                    stat.id = None;
                }
                Ok(stat)
            })
        }
        fn lstat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.stat(path)
        }
        fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
            // Compare listing stamps with listing stamps, including after a case-only rename.
            let entries = self
                .inner
                .lstat_many(paths.iter().map(|path| stored(path)).collect());
            Box::pin(async move {
                let mut entries = entries.await;
                if !self.ids {
                    for entry in entries.iter_mut().flatten() {
                        entry.stat.id = None;
                    }
                }
                entries
            })
        }
        fn canonicalize(&self, path: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
            self.inner.canonicalize(&stored(path))
        }
        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.inner.list_dir(&stored(path))
        }
        fn save(
            &self,
            path: &Path,
            data: Bytes,
            request: &SaveRequest,
        ) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.inner.save(path, data, request)
        }
        fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            let (from, replaced) = (stored(from), stored(to));
            if replaced != from {
                let _ = fs::remove_file(replaced);
            }
            self.inner.rename(&from, to)
        }
        fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.inner.move_new(&stored(from), &stored(to))
        }
    }
    let vfs: VfsLayer = Arc::new(move |inner| Arc::new(CaseInsensitive { inner, ids }));
    let h = listing_with_vfs(dir, vfs);
    assert_eq!(on_name(&h), "a");
    h
}

fn listing_with_vfs(dir: &TestDir, vfs: VfsLayer) -> Harness {
    listing_with_services(
        dir,
        ServiceOverrides {
            vfs: Some(vfs),
            ..ServiceOverrides::default()
        },
    )
    .0
}

#[test]
fn a_missing_draft_uses_the_case_rules_of_its_directory() {
    let dir = TestDir::new("draft-case");
    let source = dir.file("a", "source");
    let mut h = case_insensitive_listing(&dir, true);
    let listing = h.update(|cx| {
        let ed = cx.editor();
        ed.views[selected(ed)].buffer
    });
    visit(&mut h, &source);
    let draft = visit(&mut h, &dir.path("Next"));
    type_into(&mut h, draft, "mine", listing);
    run(
        &mut h,
        op(Kind::Move, vec![(source.clone(), dir.path("next"))], false),
    );
    assert_eq!(read(&source).as_deref(), Some("source"));
    assert!(!dir.path("next").exists());
    assert_eq!(h.buffer("Next"), "mine");
}

#[test]
fn a_save_follows_the_listed_name_even_when_the_visit_used_another_case() {
    let dir = TestDir::new("visit-case");
    let old = dir.file("a", "text\n");
    let mut h = case_insensitive_listing(&dir, true);
    let listing = h.update(|cx| {
        let ed = cx.editor();
        ed.views.get(selected(ed)).expect("a view").buffer
    });
    let file = visit(&mut h, &dir.path("A"));
    type_into(&mut h, file, "edited ", listing);
    h.keys("R").type_text("done").keys("RET").settle();
    let done = dir.path("done");
    assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&done)), Some(file));
    h.run("save", move |core| async move {
        ned_core::files::save::save(&core, file, &CancelToken::never()).await
    })
    .expect("save finished")
    .expect("saved under the new name");
    assert_eq!(read(&done).as_deref(), Some("edited text\n"));
    assert!(!old.exists() && !dir.path("A").exists());
}

#[test]
fn moving_two_open_files_redirects_only_a_clean_destination() {
    for edited in [false, true] {
        let dir = TestDir::new("open-move");
        let a = dir.file("a.txt", "first\n");
        let b = dir.file("b.txt", "second\n");
        let mut h = listing(&dir, 24);
        let listing = h.update(|cx| {
            let ed = cx.editor();
            ed.views[selected(ed)].buffer
        });
        let dest = visit(&mut h, &b);
        let source = visit(&mut h, &a);
        if edited {
            type_into(&mut h, dest, "mine ", listing);
        }
        type_into(&mut h, source, "draft ", listing);
        run(&mut h, op(Kind::Move, vec![(a.clone(), b.clone())], true));
        if edited {
            assert_eq!(read(&a).as_deref(), Some("first\n"));
            assert_eq!(read(&b).as_deref(), Some("second\n"));
            assert_eq!(h.buffer("b.txt"), "mine second\n");
            assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&a)), Some(source));
        } else {
            assert!(!a.exists());
            assert_eq!(read(&b).as_deref(), Some("first\n"));
            assert_eq!(h.buffer("b.txt"), "draft first\n");
            h.update(|cx| {
                assert_eq!(cx.editor().buffers.visiting(&b), Some(source));
                assert!(cx.editor().buffers.get(dest).is_none());
            });
        }
    }
}

#[test]
fn a_move_spares_the_source_of_a_pending_save_as() {
    use ned_core::files::save;
    use ned_core::prompt::Asker;

    let dir = TestDir::new("move-backup");
    let a = dir.file("a", "first");
    let b = dir.file("b", "second");
    let backup = dir.file("backup", "older");
    let mut h = listing(&dir, 24);
    visit(&mut h, &a);
    let dest = visit(&mut h, &b);
    let target = backup.clone();
    let done = h.run("backup", move |core| async move {
        let stop = CancelToken::detached();
        let asker = Asker::for_task(&core, stop.clone())
            .expect("free")
            .expect("frame");
        let copy = save::write_path(&core, dest, asker, target).expect("copy");
        save::save_as(&core, dest, copy, &stop).await
    });
    assert!(done.is_none() && asks_to_overwrite(&h.screen()), "{}", h.screen());
    run(&mut h, op(Kind::Move, vec![(a.clone(), b.clone())], true));
    assert_eq!(read(&a).as_deref(), Some("first"));
    assert_eq!(read(&b).as_deref(), Some("second"));
    h.keys("y").settle();
    assert_eq!(read(&backup).as_deref(), Some("second"));
    assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&backup)), Some(dest));
}

#[test]
fn a_move_rechecks_for_a_save_started_during_confirmation() {
    let dir = TestDir::new("move-confirm-save");
    let a = dir.file("a", "first");
    let b = dir.file("b", "second");
    let mut h = listing(&dir, 24);
    visit(&mut h, &a);
    let dest = visit(&mut h, &b);
    let operation = op(Kind::Move, vec![(a.clone(), b.clone())], false);
    h.update(|cx| ops::enqueue(cx, operation));
    h.wait_for(|h| h.screen().contains("Overwrite"), Duration::from_secs(10))
        .expect("question");
    let turn = h
        .run("prepare", move |core| async move {
            ned_core::files::save::save_turn(&core, dest, &CancelToken::never()).await
        })
        .expect("ready")
        .expect("save turn");
    h.keys("y").settle();
    assert!(messages(&h).contains("being saved"), "{}", messages(&h));
    assert_eq!(read(&a).as_deref(), Some("first"));
    assert_eq!(read(&b).as_deref(), Some("second"));
    drop(turn);
}

#[test]
fn move_checks_and_redirects_the_same_entry_through_alternate_spellings() {
    for parent_link in [false, true] {
        for edited in [false, true] {
            let dir = TestDir::new("move-spellings");
            let a = dir.file("a", "first");
            let (b, requested, mut h) = if parent_link {
                let b = dir.file("real/b", "second");
                if !ned_platform::test_tools::symlink_or_skip(dir.path("real"), dir.path("alias")) {
                    return;
                }
                (b, dir.path("alias/b"), listing(&dir, 24))
            } else {
                (
                    dir.file("b", "second"),
                    dir.path("B"),
                    case_insensitive_listing(&dir, false),
                )
            };
            let listing = h.update(|cx| {
                let ed = cx.editor();
                ed.views[selected(ed)].buffer
            });
            let dest = visit(&mut h, &b);
            let source = visit(&mut h, &a);
            if edited {
                type_into(&mut h, dest, "my ", listing);
            }
            run(&mut h, op(Kind::Move, vec![(a.clone(), requested.clone())], true));
            if edited {
                assert_eq!(read(&a).as_deref(), Some("first"));
                assert_eq!(read(&b).as_deref(), Some("second"));
                assert_eq!(h.buffer("b"), "my second");
            } else {
                assert!(!a.exists());
                assert_eq!(read(&requested).as_deref(), Some("first"));
                h.update(|cx| {
                    assert!(cx.editor().buffers.get(dest).is_none());
                    assert_eq!(cx.editor().buffers.visiting(&requested), Some(source));
                });
            }
        }
    }
}

#[test]
fn a_visit_through_a_final_symlink_does_not_claim_its_targets_move() {
    let dir = TestDir::new("move-final-link");
    let a = dir.file("a", "first");
    let b = dir.file("b", "second");
    let link = dir.path("link");
    if !ned_platform::test_tools::symlink_or_skip(&a, &link) {
        return;
    }
    let mut h = listing(&dir, 24);
    let listing = h.update(|cx| {
        let ed = cx.editor();
        ed.views[selected(ed)].buffer
    });
    let source = visit(&mut h, &link);
    let dest = visit(&mut h, &b);
    type_into(&mut h, dest, "my ", listing);
    run(&mut h, op(Kind::Move, vec![(a.clone(), b.clone())], true));
    assert!(!a.exists());
    assert_eq!(read(&b).as_deref(), Some("first"));
    assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&link)), Some(source));
    assert_eq!(h.buffer("b"), "my second");
}

#[test]
fn swapping_two_open_files_keeps_both_visits() {
    let dir = TestDir::new("open-swap");
    let a = dir.file("a", "first");
    let b = dir.file("b", "second");
    let mut h = listing(&dir, 24);
    let first = visit(&mut h, &a);
    let second = visit(&mut h, &b);
    swap_a_and_b(&mut h);
    h.update(|cx| {
        assert_eq!(cx.editor().buffers.visiting(&b), Some(first));
        assert_eq!(cx.editor().buffers.visiting(&a), Some(second));
    });
}

#[test]
fn a_new_extension_changes_only_an_automatic_major_mode() {
    for explicit in [false, true] {
        let dir = TestDir::new("move-mode");
        let a = dir.file("a.txt", "hello\n");
        let mut h = listing(&dir, 24);
        let b = visit(&mut h, &a);
        if explicit {
            h.update(|cx| {
                let text = ned_core::mode::named(cx.editor(), "text").expect("text");
                ned_core::mode::activate::set_major(cx, b, text).expect("explicit mode");
            });
        }
        run(&mut h, op(Kind::Move, vec![(a, dir.path("a.md"))], false));
        h.update(|cx| {
            let ed = cx.editor();
            let expected = if explicit { "text" } else { "markdown" };
            assert_eq!(
                Some(ed.buffers.get(b).expect("visit").major),
                ned_core::mode::named(ed, expected)
            );
        });
    }
}

#[test]
fn an_open_file_follows_a_name_swap_without_file_ids() {
    let dir = TestDir::new("visit-swap");
    dir.file("a", "first");
    dir.file("b", "second");
    let mut h = case_insensitive_listing(&dir, false);
    let file = visit(&mut h, &dir.path("A"));
    swap_a_and_b(&mut h);
    let new = dir.path("b");
    assert_eq!(read(&new).as_deref(), Some("first"));
    assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&new)), Some(file));
}

#[test]
fn renaming_a_file_leaves_buffers_visiting_distinct_links_at_their_own_names() {
    for symlink in [false, true] {
        let dir = TestDir::new("visit-links");
        let source = dir.file("a", "original");
        let link = dir.path("A");
        if link.exists() {
            return; // The volume cannot hold both spellings.
        }
        if symlink {
            if !ned_platform::test_tools::symlink_or_skip(&source, &link) {
                return;
            }
        } else {
            fs::hard_link(&source, &link).expect("a second name");
        }
        let mut h = listing(&dir, 24);
        let file = visit(&mut h, &link);
        run(&mut h, op(Kind::Move, vec![(source, dir.path("b"))], false));
        assert_eq!(read(&dir.path("b")).as_deref(), Some("original"));
        assert_eq!(h.update(|cx| cx.editor().buffers.visiting(&link)), Some(file));
    }
}

#[test]
fn different_entries_that_differ_only_in_case_still_conflict() {
    let dir = TestDir::new("case-conflict");
    let a = dir.file("a", "first");
    let upper = dir.path("A");
    if upper.exists() {
        return; // The volume cannot hold both spellings.
    }
    dir.file("A", "second");
    let mut h = listing(&dir, 24);
    scroll(&mut h, 1, "a");
    h.keys("C-x C-q C-e DEL A C-c C-c").settle();
    assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
    h.keys("n").settle();
    assert_eq!(read(&upper).as_deref(), Some("second"));
    assert_eq!(read(&a).as_deref(), Some("first"));

    // With two hard links, an equal id alone must not count as a change of case.
    fs::remove_file(&upper).expect("remove second file");
    fs::hard_link(&a, &upper).expect("second name");
    run(&mut h, op(Kind::Move, vec![(a, upper)], true));
    assert!(
        messages(&h).contains("Moved 0 files, 1 skipped"),
        "{}",
        messages(&h)
    );
}

#[test]
fn the_name_edit_asks_before_replacing_a_dangling_link() {
    let dir = TestDir::new("edit-link");
    let source = dir.file("a", "kept");
    let link = dir.path("b");
    if !ned_platform::test_tools::symlink_or_skip("missing", &link) {
        return;
    }
    let mut h = listing(&dir, 24);
    assert_eq!(on_name(&h), "a");
    h.keys("C-x C-q C-e DEL b C-c C-c").settle();
    assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
    h.keys("n").settle();
    assert_eq!(read(&source).as_deref(), Some("kept"));
    assert_eq!(fs::read_link(&link).expect("kept link"), Path::new("missing"));
}

fn swap_a_and_b(h: &mut Harness) {
    scroll(h, 1, "a");
    h.record_screens()
        .keys("C-x C-q C-e DEL b C-n C-e DEL a C-c C-c")
        .settle();
    assert!(
        h.screens().iter().all(|s| !asks_to_overwrite(s)),
        "{}",
        h.screen()
    );
}

#[test]
fn swapping_names_preserves_a_dangling_link_at_the_temporary_name() {
    let dir = TestDir::new("edit-aside");
    let a = dir.file("a", "first");
    let b = dir.file("b", "second");
    let link = dir.path(".#wdired-a-0");
    if !ned_platform::test_tools::symlink_or_skip("missing", &link) {
        return;
    }
    let mut h = listing(&dir, 24);
    swap_a_and_b(&mut h);
    assert_eq!(read(&a).as_deref(), Some("second"), "{}", h.screen());
    assert_eq!(read(&b).as_deref(), Some("first"));
    assert_eq!(fs::read_link(&link).expect("kept link"), Path::new("missing"));
    assert_eq!(fs::read_dir(&dir.0).expect("listing").count(), 3);
}

fn move_layer(move_new: fn(&Path, &Path) -> io::Result<()>) -> VfsLayer {
    struct Moves {
        inner: Arc<dyn Vfs>,
        move_new: fn(&Path, &Path) -> io::Result<()>,
    }
    impl Vfs for Moves {
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.inner.read(path)
        }
        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.inner.stat(path)
        }
        fn lstat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.inner.lstat(path)
        }
        fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
            self.inner.lstat_many(paths)
        }
        fn entry_ids(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<EntryId>>>> {
            self.inner.entry_ids(paths)
        }
        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.inner.list_dir(path)
        }
        fn save(
            &self,
            path: &Path,
            data: Bytes,
            request: &SaveRequest,
        ) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.inner.save(path, data, request)
        }
        fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            Box::pin(std::future::ready((self.move_new)(from, to)))
        }
        fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.inner.rename(from, to)
        }
        fn remove(&self, path: &Path, opts: ned_platform::fs::RemoveOpts) -> BoxFuture<'_, io::Result<()>> {
            self.inner.remove(path, opts)
        }
    }
    Arc::new(move |inner| Arc::new(Moves { inner, move_new }))
}

fn denied_move(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::PermissionDenied.into())
}

#[test]
fn editing_a_name_without_hard_links_asks_about_a_late_arrival() {
    let dir = TestDir::new("edit-late-no-links");
    let source = dir.file("a", "source");
    let layer = move_layer(|from, to| {
        fs::write(to, "theirs")?;
        move_without_links(from, to)
    });
    let mut h = listing_with_vfs(&dir, layer);
    h.keys("C-x C-q C-e DEL b C-c C-c").settle();
    assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
    h.keys("n").settle();
    assert_eq!(read(&source).as_deref(), Some("source"));
    assert_eq!(read(&dir.path("b")).as_deref(), Some("theirs"));
}

#[test]
fn swapping_directory_links_without_exclusive_renames_moves_the_links() {
    let dir = TestDir::new("edit-link-aside");
    let target = dir.path("target");
    fs::create_dir(&target).expect("target");
    let second = dir.path("target2");
    fs::create_dir(&second).expect("other target");
    if !ned_platform::test_tools::symlink_or_skip(&target, dir.path("a"))
        || !ned_platform::test_tools::symlink_or_skip(&second, dir.path("b"))
    {
        return;
    }
    let mut h = listing_with_vfs(&dir, move_layer(move_without_links));
    h.record_screens().keys("C-x C-q").settle();
    for (old, new, link) in [("a", "b", &target), ("b", "a", &second)] {
        scroll(&mut h, 1, &format!("{old} -> {}", link.display()));
        h.keys("C-d").type_text(new).settle();
        assert!(listed(&h, &format!("{new} -> {}", link.display())).is_some());
    }
    h.keys("C-c C-c").settle();
    assert!(h.screens().iter().all(|s| !asks_to_overwrite(s)));
    assert_eq!(fs::read_link(dir.path("a")).expect("second link"), second);
    assert_eq!(fs::read_link(dir.path("b")).expect("first link"), target);
    assert!(!dir.path(".#wdired-a-0").exists());
}

#[test]
fn a_denied_file_swap_keeps_all_names() {
    let dir = TestDir::new("edit-file-aside");
    let a = dir.file("a", "first");
    let b = dir.file("b", "second");
    let occupied = dir.file(".#wdired-a-0", "keep");
    let mut h = listing_with_vfs(&dir, move_layer(denied_move));
    swap_a_and_b(&mut h);
    assert_eq!(read(&a).as_deref(), Some("first"), "{}", h.screen());
    assert_eq!(read(&b).as_deref(), Some("second"));
    assert_eq!(read(&occupied).as_deref(), Some("keep"));
    assert_eq!(fs::read_dir(&dir.0).expect("listing").count(), 3);
}

#[test]
fn swapping_directories_without_exclusive_renames_skips_occupied_names() {
    for (layer, at_a, at_b) in [
        (move_layer(move_without_links), "second", "first"),
        (move_layer(denied_move), "first", "second"),
    ] {
        let dir = TestDir::new("edit-dir-aside");
        let a = dir.file("a/data", "first");
        let b = dir.file("b/data", "second");
        let occupied = dir.path(".#wdired-a-0");
        fs::create_dir(&occupied).expect("an empty directory");
        let link = dir.path(".#wdired-a-1");
        let linked = ned_platform::test_tools::symlink_or_skip("missing", &link);
        let mut h = listing_with_vfs(&dir, layer);
        swap_a_and_b(&mut h);
        assert_eq!(read(&a).as_deref(), Some(at_a), "{}", h.screen());
        assert_eq!(read(&b).as_deref(), Some(at_b));
        assert!(occupied.is_dir());
        if linked {
            assert_eq!(fs::read_link(&link).expect("kept link"), Path::new("missing"));
        }
        assert_eq!(
            fs::read_dir(&dir.0).expect("listing").count(),
            3 + usize::from(linked)
        );
    }
}

/// UTC suffices because the clamped date is far from New Year.
fn year_of(t: SystemTime) -> u64 {
    let mut days = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
        / 86_400;
    let mut year = 1970;
    loop {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let len = if leap { 366 } else { 365 };
        if days < len {
            return year;
        }
        days -= len;
        year += 1;
    }
}

#[test]
fn a_date_past_localtime_lists_and_the_listing_keeps_rendering() {
    let dir = TestDir::new("far-future");
    let far = dir.file("far", "");
    dir.file("near", "");
    let Some(when) = SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(9_223_372_036_854_775_000))
    else {
        return;
    };
    let dated = fs::File::options()
        .write(true)
        .open(&far)
        .and_then(|f| f.set_modified(when));
    if dated.is_err() {
        // Some file systems reject the date instead of clamping it.
        return;
    }
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let root = dir.0.to_path_buf();
    let buf = h
        .update(|cx| ned_dir::buffer::open_dir(cx, &root))
        .expect("a listing");
    h.settle();
    let name = h.update(|cx| cx.editor().buffers.get(buf).map(|b| b.name().to_string()));
    let shown = h.buffer(&name.expect("the listing's name"));
    // Some file systems clamp the date to their maximum, e.g. April 2262 on APFS.
    let stored = fs::metadata(&far).and_then(|m| m.modified()).expect("far's date");
    let expected = if stored == when {
        " 9223372036854775000 far\n".to_owned()
    } else {
        format!(" {} far\n", year_of(stored))
    };
    assert!(shown.contains(&expected), "far's date as ls prints it:\n{shown}");
    dir.file("later", "");
    h.run("test.refresh", move |core| async move {
        ned_dir::buffer::refresh(&core, buf).await
    })
    .expect("the refresh ends")
    .expect("the refresh succeeds");
    let name = h.update(|cx| cx.editor().buffers.get(buf).map(|b| b.name().to_string()));
    assert!(
        h.buffer(&name.expect("the listing's name")).contains(" later\n"),
        "the listing still renders"
    );
}

#[test]
fn an_export_keeps_marks_while_the_parent_is_unavailable() {
    let dir = TestDir::new("export-outage");
    let file = dir.file("share/a", "original");
    let share = dir.path("share");
    let offline = dir.path("offline");
    let (mut h, buf) = export_files(dir.path(""), "share", vec![Candidate::new("share/a")]);
    h.keys("m").settle();
    fs::rename(&share, &offline).expect("take the parent offline");
    h.keys("g").settle();
    assert_eq!(
        h.update(|cx| ned_dir::buffer::marked(cx.editor(), buf)),
        std::slice::from_ref(&file)
    );
    fs::rename(&offline, &share).expect("restore the parent");
    h.keys("g").settle();
    assert_eq!(
        h.update(|cx| ned_dir::buffer::marked(cx.editor(), buf)),
        std::slice::from_ref(&file)
    );
    fs::remove_file(file).expect("remove the file only");
    h.keys("g").settle();
    assert!(
        h.update(|cx| ned_dir::buffer::marked(cx.editor(), buf))
            .is_empty()
    );
}

#[test]
fn an_unavailable_export_parent_does_not_keep_a_mark_on_a_replacement_elsewhere() {
    let dir = TestDir::new("mixed-export");
    let offline = dir.file("share/a", "offline");
    let live = dir.file("live/b", "marked");
    let selected = dir.file("live/c", "selected");
    let (mut h, buf) = export_files(
        dir.path(""),
        "",
        vec![
            Candidate::new("share/a"),
            Candidate::new("live/b"),
            Candidate::new("live/c"),
        ],
    );
    h.keys("t").settle();
    assert_eq!(h.update(|cx| ned_dir::buffer::marked(cx.editor(), buf)).len(), 3);
    fs::rename(dir.path("share"), dir.path("offline")).expect("take one parent offline");
    fs::rename(&live, dir.path("previous")).expect("keep the previous file");
    dir.file("live/b", "replacement");
    h.keys("g").settle().keys("g").settle();
    let marked = h.update(|cx| ned_dir::buffer::marked(cx.editor(), buf));
    assert_eq!(marked.len(), 2);
    assert!(marked.contains(&offline) && marked.contains(&selected));
    let into = dir.path("into");
    fs::create_dir(&into).expect("target");
    h.update(|cx| ned_dir::buffer::open_dir(cx, &into))
        .expect("target listing");
    h.settle().keys("y r").settle();
    assert_eq!(read(&into.join("c")).as_deref(), Some("selected"));
    assert!(!selected.exists());
    assert_eq!(read(&live).as_deref(), Some("replacement"));
    assert!(!into.join("b").exists());
}

#[test]
fn a_stale_export_path_does_not_hide_its_healthy_sibling() {
    let dir = TestDir::new("stale-export");
    let parent = dir.file("blocked", "a file");
    dir.file("healthy", "ok");
    let (mut h, buf) = export_files(
        dir.path(""),
        "",
        vec![Candidate::new("blocked/child"), Candidate::new("healthy")],
    );
    assert!(listed(&h, "healthy").is_some(), "{}", h.screen());
    fs::remove_file(parent).expect("clear path");
    let child = dir.file("blocked/child", "now accessible");
    h.keys("g").settle().keys("t").settle();
    assert!(
        h.update(|cx| ned_dir::buffer::marked(cx.editor(), buf))
            .contains(&child)
    );
}

#[test]
fn exporting_identical_display_names_keeps_both_native_files() {
    use ned_core::list::{FileRef, LocPos, Target};

    if !ned_platform::test_tools::unix_only("Two names with the same display text") {
        return;
    }
    let dir = TestDir::new("native-names");
    let (native, display) = dir.file_with_lossy_name("native");
    let other = dir.file(display, "other");
    let paths = [native, other];
    let candidates = paths
        .iter()
        .map(|path| {
            Candidate::new(display).with_target(Target::Location {
                file: FileRef::Path(path.clone()),
                at: LocPos::Byte(0),
                end: None,
            })
        })
        .collect();
    let (mut h, buf) = export_files(dir.path(""), "caf", candidates);
    h.keys("m m").settle();
    let marked = h.update(|cx| ned_dir::buffer::marked(cx.editor(), buf));
    assert_eq!(marked.len(), 2, "{}", h.screen());
    assert!(paths.iter().all(|path| marked.contains(path)), "{marked:?}");
}

fn export_files(dir: PathBuf, input: &str, candidates: Vec<Candidate>) -> (Harness, BufferId) {
    use ned_complete::export::{Export, export_category};
    use ned_complete::source::Category;

    let mut h = Harness::new(HarnessOpts::default()).expect("harness");
    let buf = h.update(|cx| {
        let export = Export {
            prompt: "Files".into(),
            source: "files".into(),
            input: input.into(),
            dir,
            category: Category::File,
            place: None,
            candidates,
            recipe: None,
        };
        let buf = export_category(cx, export).expect("export");
        let ed = cx.editor();
        ed.show_buffer(selected(ed), buf);
        buf
    });
    h.settle();
    (h, buf)
}

fn eval(h: &mut Harness, code: &str) {
    let source = code.to_owned();
    h.run("test.lua", move |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, "test.lua", &source).map(drop)
    })
    .expect("the evaluation ran")
    .unwrap_or_else(|err| panic!("{code}: {err}"));
}

/// Disable project markers so a stray `.git` in the temp directory cannot change listing names.
fn switching_harness() -> Harness {
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    eval(
        &mut h,
        r#"ned.opt.prompt.layout = "list"
           ned.opt.buffers.visibility = { scratch = "hidden", tool = "hidden", dir = "listed" }
           ned.opt.buffers.switcher_icons = "none"
           ned.opt.project.root_markers = {}
           ned.keymap.set("global", "<f5>", "buffer.switch")"#,
    );
    h
}

fn listing_entry(name: &str, dir: &Path) -> BufferEntry {
    BufferEntry {
        name: name.to_owned(),
        kind: "dir".to_owned(),
        data: serde_json::json!({ "dir": ned_platform::path::shown(dir) }),
        props: None,
    }
}

fn session_doc(h: &mut Harness) -> SessionDoc {
    let core = h.core().clone();
    let captured = core.read(|r| record::capture(r.editor())).expect("free");
    record::finish(&core, captured)
}

fn restore_with(h: &mut Harness, entries: Vec<BufferEntry>) {
    let mut doc = session_doc(h);
    doc.buffers.extend(entries);
    restore_doc(h, doc);
}

fn restore_doc(h: &mut Harness, doc: SessionDoc) {
    h.run("restore", move |core| async move {
        restore::restore(&core, &doc).await.expect("restored");
    })
    .expect("restored at once");
    h.settle();
}

#[test]
fn a_regular_file_cannot_restore_a_directory_listing() {
    let dir = TestDir::new("replaced-dir");
    let path = dir.file("replaced", "ordinary file");
    let mut h = switching_harness();
    restore_with(&mut h, vec![listing_entry("replaced/", &path)]);
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("replaced/").expect("placeholder");
        ed.show_buffer(selected(ed), b);
    });
    h.keys("C-g").settle();
    assert!(messages(&h).contains("directory vanished"), "{}", messages(&h));
    // The session keeps a placeholder for retry. It must not become a live listing.
    h.update(|cx| {
        let ed = cx.editor();
        assert!(
            ed.buffers
                .iter()
                .all(|(buf, _)| ned_dir::buffer::render_blocks(ed, buf).is_none())
        );
    });
}

fn named_after(h: &mut Harness, name: &str) -> Vec<String> {
    h.update(|cx| {
        let mut names: Vec<String> = cx
            .editor()
            .buffers
            .iter()
            .map(|(_, b)| b.name().to_string())
            .filter(|n| n.starts_with(name))
            .collect();
        names.sort();
        names
    })
}

fn recorded(h: &mut Harness, dir: &Path) -> Vec<String> {
    let doc = h.core().read(|r| record::capture(r.editor())).expect("free").doc;
    let dir = ned_platform::path::shown(dir);
    doc.buffers
        .into_iter()
        .filter(|e| e.kind == "dir" && e.data["dir"].as_str() == Some(&*dir))
        .map(|e| e.name)
        .collect()
}

/// Record the inactive tab first to catch the selected listing taking its placeholder.
#[test]
fn a_directory_restored_twice_in_two_tabs_shows_its_listing_in_both() {
    let dir = TestDir::new("tabs");
    dir.file("listed/inside.txt", "");
    let listed = dir.path("listed");
    let name = ned_core::files::visit::abbreviate_dir(&listed);
    let suffixed = format!("{name}<2>");
    let mut h = switching_harness();
    // Give each tab a window to restore before replacing the scratch buffers with listings.
    let stand_ins = h.update(|cx| {
        let ed = cx.editor();
        let first = ed.create_buffer(BufferSpec::new(&suffixed, BufferKind::Scratch));
        let second = ed.create_buffer(BufferSpec::new(&name, BufferKind::Scratch));
        let frame = ed.focused_frame().expect("a frame");
        let view = ed.focused_view(frame).expect("a window");
        ed.show_buffer(view, first);
        tab::new_tab(ed, frame, None, second).expect("a second tab");
        [first, second]
    });
    let mut doc = session_doc(&mut h);
    doc.buffers.retain(|e| e.name != name && e.name != suffixed);
    doc.buffers
        .extend([listing_entry(&suffixed, &listed), listing_entry(&name, &listed)]);
    h.update(|cx| stand_ins.into_iter().for_each(|b| cx.editor().kill_buffer(b)));
    restore_doc(&mut h, doc);
    assert_eq!(named_after(&mut h, &name), std::slice::from_ref(&name));
    h.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("a frame");
        tab::select_tab(ed, frame, 0).expect("the first tab");
    });
    h.keys("C-g");
    h.settle();
    assert!(
        h.screen().contains("inside.txt"),
        "the first tab lists it:\n{}",
        h.screen()
    );
    assert_eq!(named_after(&mut h, &name), std::slice::from_ref(&name));
    assert_eq!(recorded(&mut h, &listed), [name]);
}

fn date(path: &Path, when: SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(when))
        .expect("a date");
}

fn listing(dir: &TestDir, rows: u16) -> Harness {
    let mut h = Harness::new(HarnessOpts {
        rows,
        ..HarnessOpts::default()
    })
    .expect("a harness");
    let root = dir.0.to_path_buf();
    h.update(|cx| ned_dir::buffer::open_dir(cx, &root))
        .expect("a listing");
    h.settle();
    h
}

fn selected(ed: &Editor) -> ViewId {
    ed.focused_frame()
        .and_then(|f| ed.focused_view(f))
        .expect("a window")
}

fn shown(ed: &Editor, view: ViewId) -> &Text {
    let v = ed.views.get(view).expect("a view");
    ed.buffers.get(v.buffer).expect("its buffer").text()
}

fn listed(h: &Harness, name: &str) -> Option<u32> {
    h.core()
        .read(|r| {
            let text = shown(r.editor(), selected(r.editor()));
            let at = text
                .slice(0..text.len())
                .to_string()
                .find(&format!(" {name}\n"))?;
            Some(text.line_of(at))
        })
        .expect("the core is free")
}

fn line_of(h: &Harness, name: &str) -> u32 {
    listed(h, name).expect("its line")
}

fn scroll(h: &mut Harness, top: u32, name: &str) {
    let line = line_of(h, name);
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected(ed);
        let text = shown(ed, view).clone();
        let v = ed.views.get_mut(view).expect("its view");
        let mut start = v.layout.top();
        start.block = top;
        v.layout.set_top(start);
        v.sels = ned_text::SelectionSet::new(text.line_range(line).end - name.len());
    });
    h.settle();
    let shown_top = h
        .core()
        .read(|r| {
            let ed = r.editor();
            ed.views.get(selected(ed)).expect("a view").layout.top().block
        })
        .expect("the core is free");
    assert_eq!(shown_top, top, "the window starts on line {top}");
}

fn on_name(h: &Harness) -> String {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let view = selected(ed);
            let head = ed.views.get(view).expect("its view").sels.primary().head;
            let text = shown(ed, view);
            let shown = text.slice(text.line_range(text.line_of(head))).to_string();
            shown.split_whitespace().last().unwrap_or_default().to_string()
        })
        .expect("the core is free")
}

fn visit(h: &mut Harness, path: &Path) -> BufferId {
    let path = path.to_path_buf();
    h.run("visit", move |core| async move {
        ned_core::files::visit::find_noselect(&core, &path, &CancelToken::never()).await
    })
    .expect("visited at once")
    .expect("a buffer")
}

fn type_into(h: &mut Harness, buf: BufferId, text: &str, back: BufferId) {
    let show = |h: &mut Harness, b: BufferId| {
        h.update(|cx| {
            let ed = cx.editor();
            let view = selected(ed);
            ed.show_buffer(view, b);
        });
        h.settle();
    };
    show(h, buf);
    h.type_text(text);
    h.settle();
    show(h, back);
}

mod pending {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Gate {
        entered: AtomicBool,
        release: Notify,
        block_second_move: AtomicBool,
        cancel_after_page: std::sync::OnceLock<CancelToken>,
        quit_on_next_page: std::sync::OnceLock<Arc<ned_base::QuitGen>>,
        later_pages: std::sync::atomic::AtomicUsize,
    }

    struct Held(Arc<dyn Vfs>, Arc<Gate>);
    impl Vfs for Held {
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.0.read(path)
        }
        fn read_at(&self, path: &Path, offset: u64, len: u64) -> BoxFuture<'_, io::Result<Bytes>> {
            let hold = path.ends_with("slow.tgz") && offset == 0;
            let read = self.0.read_at(path, offset, len);
            Box::pin(async move {
                let page = read.await?;
                if hold {
                    self.1.entered.store(true, Ordering::SeqCst);
                    self.1.release.notified().await;
                }
                if offset != 0
                    && let Some(quit) = self.1.quit_on_next_page.get()
                {
                    self.1.later_pages.fetch_add(1, Ordering::SeqCst);
                    quit.bump();
                }
                if let Some(token) = self.1.cancel_after_page.get() {
                    assert_eq!(offset, 0, "another page requested after cancellation");
                    token.cancel();
                }
                Ok(page)
            })
        }
        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            if path.ends_with("A") {
                return self.0.stat(&path.with_file_name("a"));
            }
            let result = self.0.stat(path);
            if !path.ends_with("slow-link") {
                return result;
            }
            Box::pin(async move {
                self.1.entered.store(true, Ordering::SeqCst);
                self.1.release.notified().await;
                result.await
            })
        }
        fn stat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<Stat>>> {
            self.0.stat_many(paths)
        }
        fn attributes(&self, _: &Path) -> ned_platform::fs::Attributes {
            ned_platform::fs::Attributes::WINDOWS
        }
        fn set_permissions(&self, path: &Path, mode: u32) -> BoxFuture<'_, io::Result<()>> {
            self.0.set_permissions(path, mode)
        }
        fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
            // A single stat can supply an id missing from the listing.
            Box::pin(async move {
                let case_change = paths.len() == 2 && paths[1].ends_with("A");
                let hold = case_change || paths.iter().any(|path| path.ends_with("late"));
                let failed = paths.len() == 2 && paths[1].ends_with("occupied");
                let mut entries = self.0.lstat_many(paths).await;
                if failed {
                    entries[1] = None;
                }
                if case_change {
                    entries[1] = entries[0].clone();
                }
                if hold {
                    self.1.entered.store(true, Ordering::SeqCst);
                    self.1.release.notified().await;
                }
                if !case_change {
                    for entry in entries.iter_mut().flatten() {
                        entry.stat.id = None;
                    }
                }
                entries
            })
        }
        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            if path.ends_with("failing") {
                return Box::pin(async move {
                    self.1.entered.store(true, Ordering::SeqCst);
                    self.1.release.notified().await;
                    Err(io::Error::other("root read failed"))
                });
            }
            self.0.list_dir(path)
        }
        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.0.save(p, data, request)
        }
        fn lstat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.lstat(path)
        }
        fn create_dir_all(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.create_dir_all(path)
        }
        fn symlink(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            let create = self.0.symlink(from, to);
            if !from.ends_with("slow-target") {
                return create;
            }
            Box::pin(async move {
                create.await?;
                self.1.entered.store(true, Ordering::SeqCst);
                self.1.release.notified().await;
                Ok(())
            })
        }
        fn remove_file(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.remove_file(path)
        }
        fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            if from.ends_with("b") && to.ends_with("a") && self.1.block_second_move.load(Ordering::SeqCst) {
                return Box::pin(std::future::ready(Err(io::Error::other("second move failed"))));
            }
            if to.ends_with("b") {
                return Box::pin(std::future::ready(Err(io::Error::other("move failed"))));
            }
            self.0.move_new(from, to)
        }
        fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.rename(from, to)
        }
    }

    fn gated() -> (Harness, Arc<Gate>) {
        let gate = Arc::new(Gate::default());
        let held = gate.clone();
        let mut options = HarnessOpts::default();
        options.services.vfs = Some(Arc::new(move |inner| Arc::new(Held(inner, held.clone()))));
        (Harness::new(options).expect("harness"), gate)
    }

    fn slow_archive(dir: &TestDir, data: &[u8]) -> (Harness, Arc<Gate>) {
        let file = fs::File::create(dir.path("slow.tgz")).expect("archive");
        // Keep the archive as large as the member to exercise later page requests.
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(file, flate2::Compression::none()));
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o600);
        tar.append_data(&mut header, "note", data).expect("member");
        tar.into_inner().expect("tar").finish().expect("gzip");
        let (mut h, gate) = gated();
        h.update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("")))
            .expect("listing");
        h.settle();
        (h, gate)
    }

    fn expect_opening(h: &mut Harness, gate: &Gate, name: &str) {
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("archive read");
        h.advance(Duration::from_secs(1));
        let said = h.echo().unwrap_or_default();
        assert!(said.contains(name) && said.contains("to cancel"), "{said}");
    }

    #[test]
    fn quit_stops_background_visits_to_an_archive_and_its_member() {
        let dir = TestDir::new("stop-archive");
        let (mut h, gate) = slow_archive(&dir, b"ok");
        for name in ["slow.tgz", "note"] {
            gate.entered.store(false, Ordering::SeqCst);
            h.keys("RET");
            expect_opening(&mut h, &gate, name);
            h.keys("C-g");
            gate.release.notify_waiters();
            h.settle();
            assert_eq!(on_name(&h), name, "quit kept the listing");

            gate.release.notify_one();
            h.keys("RET").settle();
        }
        assert_eq!(h.buffer("note (slow.tgz)"), "ok");
    }

    #[test]
    fn clicking_an_archive_offers_quit_and_stops_the_worker_between_pages() {
        use ned_core::list::mouse;
        use ned_display::MouseButton;

        let dir = TestDir::new("click-archive");
        let (mut h, gate) = slow_archive(&dir, &vec![1; 2 << 20]);
        h.update(|cx| {
            let ed = cx.editor();
            let view = selected(ed);
            let buf = ed.views.get(view).expect("listing").buffer;
            ed.flush(buf);
            let head = ed.views.get(view).expect("listing").sels.primary().head;
            let pos = (0., 0.);
            mouse::press(cx, view, head, pos, MouseButton::Left, 1, false);
            let _ = mouse::release(cx, Some(pos));
        });
        expect_opening(&mut h, &gate, "slow.tgz");
        // The worker fetches subsequent pages while the harness waits for the pool to go idle.
        gate.quit_on_next_page
            .set(h.core().services().interrupt.quit.clone())
            .expect("quit");
        gate.release.notify_one();
        h.settle();
        assert_eq!(gate.later_pages.load(Ordering::SeqCst), 1);
        assert_eq!(on_name(&h), "slow.tgz");
    }

    #[test]
    fn archive_refresh_observes_the_generation_cancelled_after_one_page() {
        use ned_core::buffer::provider::Refresh;
        use ned_core::list::provider;
        use ned_dir::archive::{Format, listing};

        let dir = TestDir::new("refresh-pages");
        let path = dir.path("pages.tar");
        let mut tar = tar::Builder::new(fs::File::create(&path).expect("archive"));
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o600);
        header.set_size(1 << 20);
        tar.append_data(&mut header, "data", &vec![1; 1 << 20][..])
            .expect("member");
        drop(tar.into_inner().expect("tar"));
        let (mut h, gate) = gated();
        let (buf, _) = h
            .run("visit", move |core| async move {
                listing::visit_in(&core, &path, Format::Tar, None).await
            })
            .expect("visit ended")
            .expect("archive");
        let (generation, reader) = h.update(|cx| {
            let ed = cx.editor();
            let (generation, cancel) = provider::begin(ed, buf).expect("refresh");
            gate.cancel_after_page.set(cancel).expect("first refresh");
            (
                generation,
                ed.buffers
                    .get(buf)
                    .expect("listing")
                    .provider
                    .clone()
                    .expect("provider"),
            )
        });
        let result = h.run("refresh", move |core| reader.refresh(core, buf, Refresh::User));
        h.update(|cx| provider::end(cx.editor(), buf, generation));
        assert!(matches!(result, Some(Err(ned_core::CmdError::Cancelled))));
    }

    #[test]
    fn extraction_does_not_finish_a_directory_on_its_replacement() {
        use ned_dir::archive::{
            index::{Format, Member},
            member::{self, Extract},
        };
        use ned_platform::fs::FileType;
        let dir = TestDir::new("extract-replaced-dir");
        if !ned_platform::test_tools::symlink_or_skip("missing", dir.path("probe")) {
            return;
        }
        let (mut h, gate) = gated();
        let into = dir.path("out");
        let result = Rc::new(RefCell::new(None));
        let done = result.clone();
        h.run("extract", move |core| async move {
            let items = vec![
                Extract {
                    to: into.join("empty"),
                    member: Member {
                        kind: FileType::Dir,
                        mode: 0o755,
                        mtime: 1_700_000_000,
                        ..Default::default()
                    },
                },
                Extract {
                    to: into.join("link"),
                    member: Member {
                        kind: FileType::Symlink,
                        link: Some("slow-target".into()),
                        ..Default::default()
                    },
                },
            ];
            let extracted = member::extract(
                &core,
                (Path::new("files.tar"), Format::Tar),
                (member::Directory::Chosen(&into), &Default::default()),
                items,
                &Default::default(),
                &CancelToken::never(),
            )
            .await;
            *done.borrow_mut() = Some(extracted);
        });
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("second member");
        fs::rename(dir.path("out/empty"), dir.path("aside")).expect("move the directory");
        let file = dir.file("out/empty", "replacement");
        let metadata = || {
            let meta = fs::metadata(&file).expect("file");
            (meta.modified().expect("time"), meta.permissions())
        };
        let before = metadata();
        gate.release.notify_one();
        h.settle();
        assert!(matches!(result.take(), Some(Err(_))));
        assert_eq!(metadata(), before);
    }

    #[test]
    fn cancelling_the_last_extraction_lookup_keeps_a_previously_approved_target() {
        use ned_dir::archive::{
            index::{Format, Member},
            member::{self, Extract},
        };
        let (mut h, gate) = gated();
        let dir = TestDir::new("stop-extraction");
        let old = dir.file("slow-link/report", "keep");
        let path = old.clone();
        let into = dir.path("slow-link");
        let cancel = CancelToken::detached();
        let token = cancel.clone();
        let result = Rc::new(RefCell::new(None));
        let done = result.clone();
        h.run("extract link", move |core| async move {
            let item = Extract {
                member: Member {
                    path: "report".into(),
                    kind: ned_platform::fs::FileType::Symlink,
                    link: Some("elsewhere".into()),
                    ..Member::default()
                },
                to: path.clone(),
            };
            let dest = ned_platform::fs::transfer::Destination::inspect(&*core.services().vfs, path.clone())
                .await
                .expect("approved entry");
            let approved = [(path, dest)].into_iter().collect();
            let extracted = member::extract(
                &core,
                (Path::new("links.tar"), Format::Tar),
                (member::Directory::Chosen(&into), &Default::default()),
                vec![item],
                &approved,
                &token,
            )
            .await;
            *done.borrow_mut() = Some(extracted);
        });
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("last directory check");
        cancel.cancel();
        h.advance(Duration::ZERO);
        assert!(matches!(result.take(), Some(Err(ned_core::CmdError::Cancelled))));
        gate.release.notify_one();
        h.settle();
        assert_eq!(read(&old).as_deref(), Some("keep"));
        assert!(!old.is_symlink());
    }

    #[test]
    fn a_content_search_keeps_a_later_flag_and_reports_a_skipped_file_with_the_count() {
        let dir = TestDir::new("mark-while-searching");
        for (i, name) in ["a", "b", "c"].into_iter().enumerate() {
            date(
                &dir.file(name, "needle"),
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i as u64 * 10),
            );
        }
        dir.file("plain", "other");
        let gone = dir.file("gone", "needle");
        if !ned_platform::test_tools::symlink_or_skip("plain", dir.path("slow-link")) {
            return;
        }
        let (mut h, gate) = gated();
        h.update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("")))
            .expect("listing");
        h.settle();
        scroll(&mut h, 1, "a");
        h.keys("M-x dir.mark_containing RET")
            .type_text("needle")
            .keys("RET");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("checking the link");
        h.advance(Duration::from_secs(1)).keys("d").settle();
        scroll(&mut h, 1, "c");
        h.keys("m").settle();
        scroll(&mut h, 1, "c");
        h.keys("u").settle();
        h.keys("M-x dir.sort RET").settle();
        assert!(line_of(&h, "c") < line_of(&h, "b") && line_of(&h, "b") < line_of(&h, "a"));
        fs::remove_file(gone).expect("make one search root unavailable");
        gate.release.notify_one();
        h.settle();
        assert!(line_text(&h, "a").starts_with('D'), "{}", h.screen());
        assert!(line_text(&h, "b").starts_with('*'), "{}", h.screen());
        assert!(line_text(&h, "c").starts_with(' '), "{}", h.screen());
        let log = messages(&h);
        assert!(
            log.contains("1 file marked. Search incomplete: 1 skipped"),
            "{log}"
        );
    }

    #[test]
    fn quitting_a_background_file_search_stops_it_while_results_are_loading() {
        let (mut h, gate) = gated();
        let dir = TestDir::new("stop-search");
        dir.file("late", "hit");
        h.update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("")))
            .expect("listing");
        h.settle();
        h.keys("M-x dir.find_files RET RET").type_text("late").keys("RET");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("reading the found file");
        h.advance(Duration::from_secs(1));
        h.keys("C-g");
        h.wait_for(
            |h| h.buffer("Fd: late").contains("Search stopped.  0 files found"),
            Duration::from_secs(5),
        )
        .expect("quit does not wait for file metadata");
        gate.release.notify_one();
        h.settle();
        assert!(
            h.buffer("Fd: late").contains("Search stopped.  0 files found"),
            "{}",
            h.screen()
        );
        assert!(!h.buffer("Fd: late").contains("late"));
    }

    #[test]
    fn cancelling_a_staged_link_edit_preserves_the_old_target_and_cleans_up() {
        let dir = TestDir::new("cancel-link-edit");
        let link = dir.path("link");
        if !ned_platform::test_tools::symlink_or_skip("old", &link) {
            return;
        }
        let (mut h, gate) = gated();
        h.update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("")))
            .expect("listing");
        h.settle();
        h.keys("C-x C-q").settle();
        retype(&mut h, "link -> ", "old", "slow-target");
        h.keys("C-c C-c");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("staged replacement");
        h.update(|cx| ops::cancel_writes(cx.editor()));
        gate.release.notify_one();
        h.settle();
        assert_eq!(fs::read_link(&link).expect("original link"), Path::new("old"));
        assert_eq!(fs::read_dir(&dir.0).expect("directory").count(), 1);
        assert!(
            messages(&h).contains("Applied 0 edits, 1 refused"),
            "{}",
            messages(&h)
        );
    }

    #[test]
    fn quitting_a_slow_directory_rename_does_not_queue_it_after_backgrounding() {
        let (mut h, gate) = gated();
        let dir = TestDir::new("cancel-rename");
        let source = dir.file("a/child", "keep");
        h.update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("")))
            .expect("listing");
        h.settle();
        h.record_screens().keys("R").type_text("A").keys("M-RET");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("target lookup");
        h.advance(Duration::from_secs(1));
        assert!(h.screen().contains("Rename: checking"), "{}", h.screen());
        h.keys("C-g");
        gate.release.notify_one();
        h.settle();
        assert_eq!(read(&source).as_deref(), Some("keep"));
        assert!(
            fs::read_dir(&dir.0)
                .expect("listing")
                .any(|e| e.expect("entry").file_name() == "a")
        );
        assert!(!h.update(|cx| ops::busy(cx.editor())));
        assert!(h.screens().iter().all(|s| !s.contains("Moved 1 file")));
    }

    #[test]
    fn a_hard_link_alias_is_skipped_even_without_bulk_ids() {
        let dir = TestDir::new("hard-link-alias");
        let kept = dir.file("kept", "original");
        fs::create_dir(dir.path("other")).expect("another parent");
        let alias = dir.path("other/alias");
        fs::hard_link(&kept, &alias).expect("alias");
        let (mut h, _) = gated();
        run(&mut h, op(Kind::Hardlink, vec![(kept, alias.clone())], true));
        assert!(h.buffer("Messages").contains("1 skipped"));
        assert_eq!(read(&alias).as_deref(), Some("original"));
    }

    fn swap_names(dir: &TestDir, block_second_move: bool) -> Harness {
        let (mut h, gate) = gated();
        dir.file("a", "first");
        dir.file("b", "second");
        h.update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("")))
            .expect("listing");
        h.settle();
        h.keys("C-x C-q").settle();
        eval(
            &mut h,
            r#"local b = ned.view.current().buffer
            local text = b:text()
            local a = assert(text:find(" a\n", 1, true))
            local z = assert(text:find(" b\n", 1, true))
            b:replace(z, z+1, "a")
            b:replace(a, a+1, "b")"#,
        );
        // Fail b -> a only after a has moved to its temporary name.
        gate.block_second_move.store(block_second_move, Ordering::SeqCst);
        h.keys("C-c C-c").settle();
        h
    }

    #[test]
    fn the_name_edit_still_asks_after_a_failed_destination_lookup() {
        let dir = TestDir::new("failed-target");
        let a = dir.file("a", "first");
        let old = dir.file("occupied", "second");
        let (mut h, _) = gated();
        h.update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("")))
            .expect("listing");
        h.settle();
        h.keys("C-x C-q C-e DEL")
            .type_text("occupied")
            .keys("C-c C-c")
            .settle();
        assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
        h.keys("n").settle();
        assert_eq!(read(&a).as_deref(), Some("first"));
        assert_eq!(read(&old).as_deref(), Some("second"));
    }

    #[test]
    fn a_move_does_not_keep_retrying_a_taken_name_it_cannot_look_up() {
        let dir = TestDir::new("occupied-target");
        let from = dir.file("a", "first");
        let to = dir.file("occupied", "second");
        let (mut h, _) = gated();
        let move_file = op(Kind::Move, vec![(from.clone(), to.clone())], false);
        h.update(|cx| ops::enqueue(cx, move_file));
        h.wait_for(
            |h| h.screen().contains("Overwrite 'occupied'?"),
            Duration::from_secs(5),
        )
        .expect("the exclusive move found a conflict");
        h.keys("n").settle();
        assert_eq!(read(&from).as_deref(), Some("first"));
        assert_eq!(read(&to).as_deref(), Some("second"));
    }

    #[test]
    fn the_name_edit_asks_about_a_file_created_after_the_lookup() {
        let dir = TestDir::new("late-target");
        let a = dir.file("a", "first");
        let (mut h, gate) = gated();
        h.update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("")))
            .expect("listing");
        h.settle();
        h.keys("C-x C-q C-e DEL").type_text("late").keys("C-c C-c");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("destination lookup");
        let late = dir.file("late", "second");
        gate.release.notify_one();
        h.settle();
        assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
        h.keys("n").settle();
        assert_eq!(read(&a).as_deref(), Some("first"));
        assert_eq!(read(&late).as_deref(), Some("second"));
    }

    #[test]
    fn a_link_replaced_while_its_new_target_is_staged_keeps_the_replacement() {
        let dir = TestDir::new("staged-link");
        let link = dir.path("link");
        if !ned_platform::test_tools::symlink_or_skip("old", &link) {
            return;
        }
        let (mut h, gate) = gated();
        h.update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("")))
            .expect("listing");
        h.settle().keys("C-x C-q").settle();
        retype(&mut h, "link -> ", "old", "slow-target");
        h.keys("C-c C-c");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("the new link is ready");
        fs::remove_file(&link).expect("remove old link");
        dir.file("link", "replacement");
        gate.release.notify_one();
        h.settle();
        assert_eq!(read(&link).as_deref(), Some("replacement"), "{}", messages(&h));
        assert_eq!(fs::read_dir(&dir.0).expect("the directory").count(), 1);
        assert!(
            messages(&h).contains("Applied 0 edits, 1 refused"),
            "{}",
            messages(&h)
        );
    }

    #[test]
    fn a_failed_cycle_restores_the_original_if_still_available() {
        let dir = TestDir::new("restore-cycle");
        let h = swap_names(&dir, true);
        assert!(messages(&h).contains("second move failed"), "{}", messages(&h));
        assert_eq!(read(&dir.path("a")).as_deref(), Some("first"));
        assert_eq!(read(&dir.path("b")).as_deref(), Some("second"));
        assert!(!dir.path(".#wdired-a-0").exists());
    }

    #[test]
    fn a_failed_cycle_identifies_the_staged_file() {
        let dir = TestDir::new("cycle");
        let h = swap_names(&dir, false);
        let name = ".#wdired-a-0";
        assert_eq!(read(&dir.path("a")).as_deref(), Some("second"));
        assert_eq!(read(&dir.path(name)).as_deref(), Some("first"));
        assert!(
            messages(&h).contains(&format!(
                "file left at {}",
                ned_platform::path::shown(&dir.path(name))
            )),
            "{}",
            messages(&h)
        );
    }
}

fn messages(h: &Harness) -> String {
    h.buffer("Messages")
}

#[test]
fn the_buffers_of_deleted_files_say_so_and_keep_their_text() {
    let dir = TestDir::new("void-told");
    dir.file("old_folder/kept.txt", "kept\n");
    dir.file("old_folder/edited.txt", "edited\n");
    let mut h = listing(&dir, 24);
    let parent = h.update(|cx| {
        let ed = cx.editor();
        ed.views.get(selected(ed)).expect("a view").buffer
    });
    let void = dir.path("old_folder");
    let kept = visit(&mut h, &void.join("kept.txt"));
    let edited = visit(&mut h, &void.join("edited.txt"));
    type_into(&mut h, edited, "unsaved ", parent);
    run(&mut h, delete_op(&void));
    h.wait_for(
        |h| messages(h).contains("edited.txt was deleted on disk"),
        Duration::from_secs(20),
    )
    .expect("the modified buffer is told");
    h.settle();
    let text = |buf: BufferId| {
        h.core()
            .read(|r| {
                let b = r.editor().buffers.get(buf).expect("the buffer");
                (b.text().slice(0..b.text().len()).to_string(), b.modified())
            })
            .expect("the core is free")
    };
    let log = messages(&h);
    assert!(log.contains("kept.txt was deleted on disk"), "{log}");
    assert_eq!(
        text(kept),
        ("kept\n".to_owned(), false),
        "the unmodified buffer stays"
    );
    assert_eq!(
        text(edited),
        ("unsaved edited\n".to_owned(), true),
        "the modified buffer keeps its text"
    );
    assert!(
        !void.exists() && !dir.path("old_folder/edited.txt").exists(),
        "nothing is written back"
    );
    assert!(!log.contains("No such file"), "no error:\n{log}");
}

fn change_attribute(h: &mut Harness, key: &str, answer: &str) -> String {
    h.keys(key);
    h.settle();
    let prompt = h.screen();
    h.type_text(answer);
    h.keys("RET");
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(20),
    )
    .expect("the operation ends");
    h.settle();
    prompt
}

#[test]
fn submitting_the_recalled_mode_preserves_the_referents_permissions() {
    if !ned_platform::test_tools::unix_only("Unix permission and special bits") {
        return;
    }
    for mode in [0o600, 0o1777, 0o4755, 0o2640] {
        let dir = TestDir::new("recall-mode");
        let target = dir.file("target", "private");
        if !ned_platform::test_tools::symlink_or_skip("target", dir.path("a")) {
            return;
        }
        ned_platform::test_tools::set_mode(&target, mode).expect("target permissions");
        let mut h = listing(&dir, 24);
        scroll(&mut h, 1, "a -> target");
        h.keys("M").settle();
        h.keys("M-n RET").settle();
        assert!(messages(&h).contains("Changed the mode of"), "{}", messages(&h));
        assert_eq!(
            ned_platform::test_tools::mode(&target)
                .expect("stat")
                .expect("Unix mode")
                & 0o7777,
            mode
        );
    }
}

#[test]
fn native_touch_refuses_a_nonexistent_date_and_keeps_the_old_time() {
    if ned_platform::fs::ops::HAS_TOUCH {
        return;
    }
    let dir = TestDir::new("bad-date");
    let file = dir.file("a.txt", "a\n");
    let modified = || fs::metadata(&file).expect("file").modified().expect("time");
    let old = modified();
    let mut h = listing(&dir, 24);
    change_attribute(&mut h, "T", "202602310000");
    assert_eq!(modified(), old);
    h.keys("M-x dir.ops_log RET").settle();
    assert!(h.buffer(ops::LOG_BUFFER).contains("invalid date format"));
}

#[test]
fn chmod_where_only_read_only_is_kept_says_what_it_did_and_owners_are_refused_at_once() {
    // Use the file system's answer because a Unix host over SSH still supports chmod.
    let attrs = ned_platform::fs::ops::attributes();
    let read_only_only = attrs.modes == ned_platform::fs::ModeBits::ReadOnly;
    let dir = TestDir::new("attrs");
    let file = dir.file("a.txt", "a\n");
    let mut h = listing(&dir, 24);
    let line = line_of(&h, "a.txt");
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected(ed);
        let at = shown(ed, view).line_range(line).end - "a.txt".len();
        ed.views.get_mut(view).expect("its view").sels = ned_text::SelectionSet::new(at);
    });
    h.settle();
    let hint = format!("({} keeps only read-only)", attrs.system);
    let prompt = change_attribute(&mut h, "M", "444");
    assert!(prompt.contains("Change mode of a.txt to"), "{prompt}");
    assert_eq!(prompt.contains(&hint), read_only_only, "{prompt}");
    assert!(fs::metadata(&file).expect("the file").permissions().readonly());
    change_attribute(&mut h, "M", "u+w");
    assert!(!fs::metadata(&file).expect("the file").permissions().readonly());
    let log = messages(&h);
    if read_only_only {
        assert!(log.contains("a.txt: now read-only"), "{log}");
        assert!(log.contains("a.txt: now writable"), "{log}");
        assert!(
            !log.contains("x comes from the file type"),
            "nothing lost:\n{log}"
        );
    } else {
        assert!(log.contains("Changed the mode of 1 file"), "{log}");
        assert!(
            !log.contains("now read-only") && !log.contains("keeps only read-only"),
            "{log}"
        );
    }
    if attrs.owners {
        h.keys("O");
        h.settle();
        assert!(h.screen().contains("Change Owner of"), "{}", h.screen());
        h.keys("C-g");
        h.settle();
    } else {
        for (key, refused) in [
            (
                "O",
                format!(
                    "{} changes a file's owner in its Security settings, not here",
                    attrs.system
                ),
            ),
            (
                "G",
                format!(
                    "{} files have no group to change (their permissions are in the file's Security settings)",
                    attrs.system
                ),
            ),
        ] {
            h.keys(key);
            h.settle();
            let screen = h.screen();
            assert!(
                !screen.contains("Change Owner") && !screen.contains("Change Group"),
                "no prompt:\n{screen}"
            );
            assert!(messages(&h).contains(&refused), "{}", messages(&h));
        }
    }
}

fn listing_lines(h: &Harness) -> Vec<String> {
    h.core()
        .read(|r| {
            let text = shown(r.editor(), selected(r.editor()));
            text.slice(0..text.len())
                .to_string()
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .expect("the core is free")
}

#[test]
fn windows_eza_rows_support_marks_motion_and_renames() {
    if !ned_platform::RUNNING_ON_WINDOWS {
        return;
    }
    let dir = TestDir::new("winls");
    fs::create_dir(dir.path("sub")).expect("a directory");
    let a = dir.file("a.txt", "hello\n");
    date(&a, SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    let ro = dir.file("ro.txt", "x\n");
    let _restore = make_read_only(&ro);
    let hidden = dir.file("hid.txt", "x\n");
    let made = std::process::Command::new("attrib")
        .arg("+h")
        .arg(&hidden)
        .output()
        .expect("attrib runs");
    assert!(made.status.success(), "{made:?}");
    let mut h = listing(&dir, 24);
    let lines = listing_lines(&h);
    assert_eq!(lines.len(), 5, "directory header and four entries: {lines:#?}");
    let line = |lines: &[String], name: &str| {
        lines
            .iter()
            .find(|l| l.ends_with(&format!(" {name}")))
            .cloned()
            .unwrap_or_else(|| panic!("{name} in {lines:#?}"))
    };
    for (name, mode, size) in [
        ("sub", "d----", "-"),
        ("a.txt", "-a---", "6"),
        ("ro.txt", "-ar--", "2"),
        ("hid.txt", "-a-h-", "2"),
    ] {
        let row = line(&lines, name);
        assert!(row.starts_with(&format!("  {mode} {size} ")), "{row}");
        assert_eq!(row.len() - name.len(), lines[1].len() - "sub".len(), "{row}");
    }
    assert!(lines[1].ends_with(" sub"), "directories first: {lines:#?}");
    assert_eq!(on_name(&h), "sub");
    // The folded header makes the first entry the start of the visible listing.
    h.keys("M-<");
    h.settle();
    assert_eq!(on_name(&h), "sub");
    h.keys("t");
    h.settle();
    let marked = listing_lines(&h);
    assert_eq!(
        marked.iter().filter(|l| l.starts_with('*')).count(),
        4,
        "{marked:#?}"
    );
    assert!(marked[1].starts_with("* d---- - "), "{marked:#?}");
    h.keys("t");
    h.settle();
    h.keys("s");
    h.settle();
    assert!(
        listing_lines(&h)
            .last()
            .is_some_and(|row| row.ends_with(" a.txt")),
        "oldest last"
    );
    h.keys("s");
    h.settle();
    let a = line_of(&h, "a.txt");
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected(ed);
        let at = shown(ed, view).line_range(a).end - "a.txt".len();
        ed.views.get_mut(view).expect("its view").sels = ned_text::SelectionSet::new(at);
    });
    h.settle();
    change_attribute(&mut h, "M", "444");
    h.wait_for(
        |h| line(&listing_lines(h), "a.txt")[2..7] == *"-ar--",
        Duration::from_secs(20),
    )
    .expect("the r shows");
    change_attribute(&mut h, "M", "u+w");
    let a = line_of(&h, "a.txt");
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected(ed);
        let at = shown(ed, view).line_range(a).end;
        ed.views.get_mut(view).expect("its view").sels = ned_text::SelectionSet::new(at);
    });
    h.keys("C-x C-q");
    h.settle();
    h.type_text("x");
    h.keys("C-c C-c");
    h.wait_for(|_| dir.path("a.txtx").exists(), Duration::from_secs(20))
        .expect("renamed");
    h.wait_for(|h| listed(h, "a.txtx").is_some(), Duration::from_secs(20))
        .expect("listed again");
    h.keys("(");
    h.settle();
    let bare = listing_lines(&h);
    assert_eq!(&bare[1..], ["  sub", "  a.txtx", "  hid.txt", "  ro.txt"]);
}

fn listed_names(h: &Harness) -> Vec<String> {
    listing_lines(h)
        .iter()
        .skip(1)
        .filter_map(|line| line.split_whitespace().last().map(str::to_owned))
        .filter(|name| name != "." && name != "..")
        .collect()
}

fn line_text(h: &Harness, name: &str) -> String {
    listing_lines(h)
        .into_iter()
        .find(|line| line.ends_with(&format!(" {name}")))
        .expect("its line")
}

fn retype(h: &mut Harness, before: &str, old: &str, new: &str) {
    eval(
        h,
        &format!(
            r#"local b = ned.view.current().buffer
            local at = assert(b:text():find("{before}{old}\n", 1, true)) - 1 + #"{before}"
            b:replace(at, at + #"{old}", "{new}")"#
        ),
    );
}

fn asks_to_delete(h: &mut Harness) -> bool {
    h.keys("x").settle();
    let asks = h.screen().contains("Delete ");
    h.keys(if asks { "C-g" } else { "ESC" }).settle();
    asks
}

#[test]
fn going_up_in_a_shared_tree_keeps_the_other_tabs_marks() {
    use ned_core::view::ops::select;
    use ned_dir::side::show_tree;

    let dir = TestDir::new("shared-tree");
    let file = dir.file("child/marked", "keep");
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let (first, shared) = h.update(|cx| show_tree(cx, dir.path("child"))).expect("tree");
    h.settle();
    let second = h.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("frame");
        let main = ed.views[selected(ed)].buffer;
        tab::new_tab(ed, frame, None, main).expect("second tab");
        let (second, buf) = show_tree(cx, dir.path("child")).expect("second tree");
        assert_eq!(buf, shared);
        select(cx.editor(), second).expect("select tree");
        second
    });
    h.settle();
    h.keys("t").settle();
    h.update(|cx| {
        let ed = cx.editor();
        assert_eq!(ned_dir::buffer::marked(ed, shared), std::slice::from_ref(&file));
        let frame = ed.focused_frame().expect("frame");
        tab::select_tab(ed, frame, 0).expect("first tab");
        select(ed, first).expect("select tree");
    });
    h.keys("M-x dir.up RET").settle();
    h.update(|cx| {
        let ed = cx.editor();
        assert_ne!(ed.views[first].buffer, shared);
        assert_eq!(ed.views[second].buffer, shared);
        assert_eq!(ned_dir::buffer::marked(ed, shared), [file]);
    });
}

#[test]
fn exit_does_not_ask_to_stop_a_deletion_waiting_only_for_refresh() {
    let dir = TestDir::new("deleted-refresh");
    let file = dir.file("a", "original");
    let (mut h, gate) = gated_listing(&dir);
    gate.send(false).expect("hold the relist");
    let delete = delete_op(&file);
    h.update(|cx| ops::enqueue(cx, delete));
    assert!(!file.exists());
    assert!(h.update(|cx| ops::busy(cx.editor())));
    assert!(h.update(|cx| ops::pending(cx.editor()).is_empty()));
    h.keys("M-x server.exit RET").settle();
    assert!(h.screen().contains("Really exit"), "{}", h.screen());
    gate.send(true).expect("release the relist");
    h.keys("n").settle();
}

#[test]
fn stopping_duplicate_during_name_lookup_never_starts_a_copy() {
    for stop in ["C-g", "M-x dir.ops_cancel RET"] {
        let dir = TestDir::new("cancel-duplicate");
        dir.file("a", "source");
        let (mut h, gate) = gated_listing(&dir);
        gate.send(false).expect("hold directory reads");
        h.keys("M-x dir.duplicate RET").advance(Duration::from_secs(1));
        assert!(h.update(|cx| ops::busy(cx.editor())));
        h.keys(stop);
        gate.send(true).expect("release directory reads");
        h.settle();
        assert!(!dir.path("a_copy").exists(), "{stop}");
        assert!(!h.update(|cx| ops::busy(cx.editor())));
    }
}

#[test]
fn moving_during_expansion_keeps_the_same_column_as_moving_afterwards() {
    let dir = TestDir::new("expand-column");
    dir.file("a/inside", "child");
    dir.file("outside", "sibling");
    let landing = |early: bool| {
        let (mut h, gate) = gated_listing(&dir);
        if early {
            gate.send(false).expect("hold expansion");
            h.keys("TAB n");
            gate.send(true).expect("finish expansion");
        } else {
            h.keys("TAB").settle();
            h.keys("n");
        }
        h.settle();
        let line = line_of(&h, "inside");
        h.update(|cx| {
            let ed = cx.editor();
            let view = selected(ed);
            ed.flush(ed.views[view].buffer);
            let head = ed.views[view].sels.primary().head;
            let text = shown(ed, view);
            assert_eq!(text.line_of(head), line);
            head - text.line_range(line).start
        })
    };
    assert_eq!(landing(true), landing(false));
}

#[test]
fn a_later_move_cannot_overtake_duplicate_after_the_input_timeout() {
    let dir = TestDir::new("expand-duplicate");
    dir.file("a/first", "child");
    dir.file("a/second", "sibling");
    let (mut h, gate) = gated_listing(&dir);
    gate.send(false).expect("hold expansion");
    h.keys("TAB").advance(Duration::from_secs(1));
    h.keys("n C-,").advance(Duration::from_secs(1));
    assert!(!h.update(|cx| ops::busy(cx.editor())));
    assert!(!messages(&h).contains("⋯ dir.duplicate"));
    h.keys("n w");
    gate.send(true).expect("finish expansion");
    h.settle();
    assert_eq!(read(&dir.path("a/first_copy")).as_deref(), Some("child"));
    assert!(!dir.path("a/second_copy").exists());
    assert!(messages(&h).contains("Copied second"), "{}", messages(&h));
}

#[test]
fn git_gets_only_the_child_selected_before_the_next_move() {
    use ned_core::event::bus::{Scope, Subscription};
    use ned_core::event::kinds::EventKind;
    use ned_core::value::{Callback, Handle, Value};
    use std::rc::Rc;

    struct Requested(PathBuf);

    let dir = TestDir::new("expand-stage");
    let first = dir.file("a/first", "changed");
    dir.file("a/second", "also changed");
    let (mut h, gate) = gated_listing(&dir);
    eval(&mut h, "ned.opt.keys.scheme = 'emacs'");
    h.run("emacs", |core| async move {
        for report in ned_lua::unit::run_scheme(&core, false) {
            assert!(report.ok(), "{}", report.lines().join("\n"));
        }
    })
    .expect("the scheme ran");
    h.update(|cx| {
        let ed = cx.editor();
        let owner = ed.units.open("directory git request");
        ed.subscribe(Subscription {
            id: Default::default(),
            kind: EventKind::Feature(Arc::from(ned_dir::git::ACTION)),
            priority: 0,
            scope: Scope::Global,
            once: true,
            is_async: false,
            owner,
            callback: Callback::Rust(Rc::new(|cx, args| {
                if let Some(Value::List(files)) = args.get(3)
                    && let [Value::Handle(Handle::Payload(path))] = &**files
                {
                    let path = path.downcast_ref::<PathBuf>().expect("a native path");
                    cx.editor().ext.insert(Requested(path.clone()));
                }
                Ok(Value::Nil)
            })),
        });
    });
    gate.send(false).expect("hold expansion");
    h.keys("TAB n C-x v v").advance(Duration::from_secs(1));
    assert!(h.update(|cx| cx.editor().ext.get::<Requested>().is_none()));
    h.keys("n");
    gate.send(true).expect("finish expansion");
    h.settle();
    let requested = h.update(|cx| cx.editor().ext.remove::<Requested>());
    assert_eq!(requested.expect("one file for Git").0, first);
    assert_eq!(on_name(&h), "second");
}

#[test]
fn flagging_and_moving_during_expansion_keep_their_order() {
    let dir = TestDir::new("expand-flag");
    dir.file("a/first", "first");
    dir.file("a/second", "second");
    let (mut h, gate) = gated_listing(&dir);
    gate.send(false).expect("hold expansion");
    h.keys("TAB n d").advance(Duration::from_secs(1));
    h.keys("n");
    gate.send(true).expect("finish expansion");
    h.settle();
    assert!(line_text(&h, "first").starts_with(ned_dir::marks::FLAGGED));
    assert!(!line_text(&h, "second").starts_with(ned_dir::marks::FLAGGED));
}

#[test]
fn a_boundary_does_not_drop_the_correction_or_copy_name() {
    let dir = TestDir::new("expand-boundary");
    dir.file("a/first", "first");
    dir.file("a/second", "second");
    dir.file("last", "last");
    let landing = |early: bool| {
        let (mut h, gate) = gated_listing(&dir);
        if early {
            gate.send(false).expect("hold expansion");
        }
        h.keys("TAB");
        if !early {
            h.settle();
        }
        h.keys("n n n n n n p w");
        gate.send(true).expect("finish expansion");
        h.settle();
        let name = on_name(&h);
        assert!(
            !name.is_empty() && messages(&h).contains(&format!("Copied {name}")),
            "{}",
            messages(&h)
        );
        name
    };
    assert_eq!(landing(true), landing(false));
}

#[test]
fn a_project_tree_visit_waits_for_the_new_child() {
    let dir = TestDir::new("expand-visit");
    dir.file("a/folder/inside", "child contents");
    dir.file("outside", "sibling");
    let (mut h, gate) = gated_listing(&dir);
    h.update(|cx| {
        let (tree, _) = ned_dir::side::show_tree(cx, dir.path("")).expect("tree");
        ned_core::view::ops::select(cx.editor(), tree).expect("select tree");
    });
    h.settle();
    gate.send(false).expect("hold expansion");
    h.keys("TAB n RET n RET").advance(Duration::from_secs(1));
    gate.send(true).expect("finish expansion");
    h.settle();
    assert_eq!(h.buffer("inside"), "child contents");
}

#[test]
fn a_failed_expansion_cancels_commands_that_needed_its_rows() {
    let dir = TestDir::new("expand-failed");
    dir.file("a/inside", "child");
    dir.file("outside", "sibling");
    let (mut h, gate) = gated_listing(&dir);
    gate.send(false).expect("hold expansion");
    h.keys("TAB n C-, w").advance(Duration::from_secs(1));
    fs::remove_dir_all(dir.path("a")).expect("make the pending read fail");
    gate.send(true).expect("finish expansion");
    h.settle();
    assert!(!dir.path("outside_copy").exists());
    assert!(!messages(&h).contains("Copied outside"));
}

#[test]
fn a_move_lands_behind_a_command_prompt() {
    let dir = TestDir::new("expand-prompt");
    dir.file("a/inside", "child");
    let (mut h, gate) = gated_listing(&dir);
    gate.send(false).expect("hold expansion");
    h.keys("TAB n M-x");
    gate.send(true).expect("finish expansion");
    h.settle();
    h.keys("dir.copy_name RET").settle();
    assert!(messages(&h).contains("Copied inside"), "{}", messages(&h));
}

#[test]
fn a_directory_command_does_not_answer_a_later_copy_question() {
    let dir = TestDir::new("expand-copy");
    dir.file("a/inside", "child");
    let from = dir.file("source", "new");
    let to = dir.file("dest", "keep");
    let (mut h, gate) = gated_listing(&dir);
    gate.send(false).expect("hold expansion");
    h.keys("TAB !").advance(Duration::from_secs(1));
    h.update(|cx| ops::enqueue(cx, op(Kind::Copy, vec![(from, to.clone())], false)));
    let asking = |h: &Harness| h.screen().contains("Overwrite 'dest'?");
    h.wait_for(asking, Duration::from_secs(5)).expect("copy question");
    gate.send(true).expect("finish expansion");
    h.wait_for(|h| h.screen().contains("inside"), Duration::from_secs(5))
        .expect("expanded under the question");
    assert!(asking(&h), "{}", h.screen());
    h.keys("q").settle();
    assert_eq!(read(&to).as_deref(), Some("keep"));
}

#[test]
fn switching_windows_and_typing_survive_a_failed_expansion() {
    let dir = TestDir::new("expand-switch");
    dir.file("a/inside", "child");
    let (mut h, gate) = gated_listing(&dir);
    h.keys("C-x 2");
    let other = h.update(|cx| {
        let ed = cx.editor();
        let other = ed.create_buffer(BufferSpec::scratch("elsewhere"));
        ed.show_buffer(selected(ed), other);
        other
    });
    h.keys("C-x o");
    let tree = h.update(|cx| {
        let ed = cx.editor();
        ed.views[selected(ed)].buffer
    });
    gate.send(false).expect("hold expansion");
    h.keys("TAB C-x o").type_text("here");
    assert!(!h.update(|cx| cx.gate().holds_frame_for(tree)));
    assert_eq!(h.buffer("elsewhere"), "here");
    let current = h.update(|cx| {
        let ed = cx.editor();
        ed.views[selected(ed)].buffer
    });
    assert_eq!(current, other);
    fs::remove_dir_all(dir.path("a")).expect("make the pending read fail");
    gate.send(true).expect("finish expansion");
    h.settle();
    assert_eq!(h.buffer("elsewhere"), "here");
}

#[test]
fn every_step_of_a_bulk_redraw_exposes_the_complete_list_to_toggle() {
    use ned_core::section::stream::{Paint, SectionPainter};

    #[derive(Default)]
    struct Samples(Vec<usize>);

    let dir = TestDir::new("mark-install");
    for i in 0..600 {
        dir.file(&format!("f{i:03}"), "");
    }
    let mut h = listing(&dir, 24);
    h.keys("m").settle();
    let buf = h.update(|cx| {
        let ed = cx.editor();
        let buf = ed.views[selected(ed)].buffer;
        let b = ed.buffers.get_mut(buf).expect("dir");
        b.ext.insert(SectionPainter(|cx, buf, stage| {
            if matches!(stage, Paint::Chunk { .. } | Paint::Installed) {
                let b = cx.editor().buffers.get_mut(buf).expect("dir");
                let count = b.items.len();
                b.ext.get_or_default::<Samples>().0.push(count);
            }
        }));
        buf
    });
    h.keys("t");
    h.wait_for(
        |h| {
            h.core()
                .read(|r| {
                    r.editor()
                        .buffers
                        .get(buf)
                        .expect("dir")
                        .ext
                        .get::<Samples>()
                        .is_some()
                })
                .expect("core")
        },
        Duration::from_secs(5),
    )
    .expect("first install step");
    h.keys("t").settle();
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.get(buf).expect("dir");
        let counts = &b.ext.get::<Samples>().expect("samples").0;
        assert!(counts.iter().all(|&n| n == b.items.len()), "{counts:?}");
        assert_eq!(ned_dir::buffer::marked(ed, buf), [dir.path("f000")]);
    });
}

/// The listing of `dir`, whose directory reads wait while the returned gate is shut.
fn gated_listing(dir: &TestDir) -> (Harness, Arc<tokio::sync::watch::Sender<bool>>) {
    struct Gated(Arc<dyn Vfs>, tokio::sync::watch::Receiver<bool>);
    impl Vfs for Gated {
        fn remove_entry(
            &self,
            p: &Path,
            entry: &EntryId,
            cancel: CancelToken,
        ) -> BoxFuture<'_, io::Result<()>> {
            self.0.remove_entry(p, entry, cancel)
        }
        fn entry_ids(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<EntryId>>>> {
            self.0.entry_ids(paths)
        }
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.0.read(path)
        }
        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.stat(path)
        }
        fn lstat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.lstat(path)
        }
        fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
            self.0.lstat_many(paths)
        }
        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            let mut open = self.1.clone();
            let path = path.to_owned();
            Box::pin(async move {
                let _ = open.wait_for(|open| *open).await;
                self.0.list_dir(&path).await
            })
        }
        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.0.save(p, data, request)
        }
        fn copy(
            &self,
            from: &Path,
            to: &Path,
            opts: ned_platform::fs::CopyOpts,
        ) -> BoxFuture<'_, io::Result<u64>> {
            self.0.copy(from, to, opts)
        }
        fn symlink(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.symlink(from, to)
        }
        fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.rename(from, to)
        }
        fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.move_new(from, to)
        }
        fn remove(&self, path: &Path, opts: ned_platform::fs::RemoveOpts) -> BoxFuture<'_, io::Result<()>> {
            self.0.remove(path, opts)
        }
    }
    let (gate, open) = tokio::sync::watch::channel(true);
    let layer: VfsLayer = Arc::new(move |inner| Arc::new(Gated(inner, open.clone())));
    (listing_with_vfs(dir, layer), Arc::new(gate))
}

/// `L` points at `A`. Switching it to `B` turns `L/x` from a file into a directory.
fn linked_directories(name: &str) -> Option<TestDir> {
    let dir = TestDir::new(name);
    dir.file("A/x", "of A");
    dir.file("B/x/kept", "of B");
    ned_platform::test_tools::symlink_or_skip("A", dir.path("L")).then_some(dir)
}

fn point_at_b(dir: &TestDir) {
    let link = dir.path("L");
    // Windows removes a link to a directory as a directory.
    fs::remove_file(&link)
        .or_else(|_| fs::remove_dir(&link))
        .expect("remove the link");
    assert!(ned_platform::test_tools::symlink_or_skip("B", &link));
}

#[test]
fn a_new_link_with_the_same_target_is_not_the_edited_link() {
    let dir = TestDir::new("same-target");
    let link = dir.path("link");
    if !ned_platform::test_tools::symlink_or_skip("old", &link) {
        return;
    }
    let mut h = listing(&dir, 24);
    h.keys("C-x C-q").settle();
    retype(&mut h, "link -> ", "old", "new");
    fs::rename(&link, dir.path("away")).expect("keep the old link");
    assert!(ned_platform::test_tools::symlink_or_skip("old", &link));
    h.keys("C-c C-c").settle();
    assert_eq!(fs::read_link(&link).expect("the new link"), Path::new("old"));
    assert!(
        messages(&h).contains("Applied 0 edits, 1 refused"),
        "{}",
        messages(&h)
    );
}

#[test]
fn a_link_changed_during_name_editing_cannot_redirect_a_child_edit() {
    let Some(dir) = linked_directories("stale-child") else {
        return;
    };
    let mut h = listing(&dir, 24);
    scroll(&mut h, 1, "L -> A");
    h.keys("TAB").settle();
    h.keys("C-x C-q").settle();
    retype(&mut h, " ", "x", "y");
    point_at_b(&dir);
    h.keys("C-c C-c").settle();
    assert_eq!(read(&dir.path("B/x/kept")).as_deref(), Some("of B"));
    assert_eq!(read(&dir.path("A/x")).as_deref(), Some("of A"));
    assert!(
        messages(&h).contains("Applied 0 edits, 1 refused"),
        "{}",
        messages(&h)
    );
}

#[test]
fn a_prompt_cannot_redirect_a_command_to_a_replacement() {
    for (command, argument) in [
        ("copy", ""),
        ("compress_to", "out.tar.gz"),
        ("chmod", "644"),
        ("shell_command", "echo *"),
    ] {
        let dir = TestDir::new("stale-source");
        let source = dir.file("a", "original");
        let target = dir.file("b", "kept");
        let mut h = listing(&dir, 24);
        h.keys(&format!("M-x dir.{command} RET")).settle();
        if command == "copy" {
            h.keys("b RET").settle();
            assert!(h.screen().contains("Overwrite 'b'?"), "{}", h.screen());
        }
        fs::rename(&source, dir.path("away")).expect("keep the original inode");
        dir.file("a", "replacement");
        if command == "copy" {
            h.keys("y").settle();
        } else {
            h.type_text(argument).keys("RET").settle();
        }
        assert!(
            messages(&h).contains(ned_platform::fs::REPLACED),
            "{}",
            messages(&h)
        );
        assert_eq!(read(&target).as_deref(), Some("kept"));
        assert!(!dir.path("out.tar.gz").exists());
    }
}

#[test]
fn last_accepts_one_regexp_rename() {
    let dir = TestDir::new("rename-last");
    dir.file("a1", "one");
    dir.file("a2", "two");
    let mut h = listing(&dir, 24);
    h.keys("t M-x dir.rename_regexp RET a RET b RET").settle();
    h.keys(".").settle();
    assert_eq!(read(&dir.path("b1")).as_deref(), Some("one"));
    assert_eq!(read(&dir.path("a2")).as_deref(), Some("two"));
}

#[test]
fn a_replacement_while_answering_a_regexp_proposal_stays_at_its_name() {
    let dir = TestDir::new("stale-proposal");
    let file = dir.file("a", "first");
    let mut h = listing(&dir, 24);
    h.keys("M-x dir.rename_regexp RET a RET b RET").settle();
    assert!(h.screen().contains("Rename 'a' to 'b'?"), "{}", h.screen());
    fs::rename(&file, dir.path("away")).expect("move the first file aside");
    dir.file("a", "replacement");
    h.keys("y").settle();
    assert_eq!(read(&file).as_deref(), Some("replacement"), "{}", messages(&h));
    assert!(!dir.path("b").exists());
    assert!(messages(&h).contains("1 of 1 failed"), "{}", messages(&h));
}

#[test]
fn a_replaced_source_stops_its_rename_cycle_before_staging() {
    let dir = TestDir::new("stale-cycle");
    for name in ["a", "b", "c", "d"] {
        dir.file(name, name);
    }
    let mut h = listing(&dir, 24);
    // Rotate a -> b -> c -> a and rename d independently.
    h.keys("C-x C-q C-e DEL b C-n C-e DEL c C-n C-e DEL a C-n C-e DEL e")
        .settle();
    fs::rename(dir.path("b"), dir.path("backup")).expect("keep the old entry");
    dir.file("b", "replacement");
    h.keys("C-c C-c").settle();

    for (name, text) in [
        ("a", "a"),
        ("b", "replacement"),
        ("c", "c"),
        ("backup", "b"),
        ("e", "d"),
    ] {
        assert_eq!(
            read(&dir.path(name)).as_deref(),
            Some(text),
            "{name}: {}",
            messages(&h)
        );
    }
    assert_eq!(contents(&dir.path("")).len(), 5);
    assert!(
        messages(&h).contains("Applied 1 edits, 3 refused"),
        "{}",
        messages(&h)
    );
}

#[test]
fn quitting_a_name_edit_overwrite_also_stops_earlier_renames() {
    for (answer, renamed) in [("C-g", false), ("n", true)] {
        let dir = TestDir::new("quit-rename");
        for name in ["a", "b", "c"] {
            dir.file(name, name);
        }
        let mut h = listing(&dir, 24);
        h.keys("C-x C-q C-e DEL d C-n C-n C-e DEL b C-c C-c").settle();
        assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
        assert_eq!(read(&dir.path("a")).as_deref(), Some("a"));
        h.keys(answer).settle();
        assert_eq!(read(&dir.path("c")).as_deref(), Some("c"));
        assert_eq!(read(&dir.path("b")).as_deref(), Some("b"));
        assert_eq!(dir.path("a").exists(), !renamed);
        assert_eq!(dir.path("d").exists(), renamed);
    }
}

#[test]
fn declining_the_end_of_a_chain_settles_the_next_overwrite_before_any_move() {
    let dir = TestDir::new("declined-chain");
    let names = ["a", "b", "c", "d", "e"];
    for name in names {
        dir.file(name, name);
    }
    let mut h = listing(&dir, 24);
    h.keys("C-x C-q C-e DEL e C-n C-e DEL c C-n C-e DEL d C-c C-c")
        .settle();
    for (name, answer) in [("e", "y"), ("d", "n"), ("c", "C-g")] {
        assert!(
            h.buffer("Minibuf-1").contains(&format!("{name} exists")),
            "{}",
            h.screen()
        );
        assert_eq!(contents(&dir.path("")), as_named(&names));
        h.keys(answer).settle();
    }
    assert_eq!(contents(&dir.path("")), as_named(&names));
}

#[test]
fn a_failed_move_cannot_ask_to_overwrite_its_source_after_an_earlier_replacement() {
    let dir = TestDir::new("failed-chain");
    for name in ["a", "b", "c", "e"] {
        dir.file(name, name);
    }
    let mut h = listing(&dir, 24);
    h.keys("C-x C-q C-e DEL e C-n C-e DEL c C-n C-e DEL d C-c C-c")
        .settle();
    assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
    fs::rename(dir.path("c"), dir.path("away")).expect("replace c while deciding about e");
    dir.file("c", "replacement");
    h.keys("y").settle();
    assert!(!asks_to_overwrite(&h.screen()), "{}", h.screen());
    assert_eq!(read(&dir.path("e")).as_deref(), Some("a"));
    assert_eq!(read(&dir.path("b")).as_deref(), Some("b"));
    assert_eq!(read(&dir.path("c")).as_deref(), Some("replacement"));
}

#[test]
fn accepting_an_overwrite_does_not_replace_a_new_arrival() {
    for in_place in [false, true] {
        for method in ["edit", "regexp", "move", "copy"] {
            let dir = TestDir::new("stale-overwrite");
            let source = dir.file("a", "source");
            let target = dir.file("b", "first");
            let mut h = listing(&dir, 24);
            if matches!(method, "move" | "copy") {
                let kind = if method == "move" { Kind::Move } else { Kind::Copy };
                let operation = op(kind, vec![(source.clone(), target.clone())], false);
                h.update(|cx| ops::enqueue(cx, operation));
                h.settle();
                assert!(h.screen().contains("Overwrite 'b'?"), "{}", h.screen());
            } else if method == "regexp" {
                rename_marked_by(&mut h, "^a$", "b");
                assert!(h.screen().contains("Overwrite 'b'?"), "{}", h.screen());
            } else {
                h.keys("C-x C-q C-e DEL b C-c C-c").settle();
                assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
            }
            if !in_place {
                fs::rename(&target, dir.path("away")).expect("save the first file");
            }
            dir.file("b", "replacement");
            h.keys("y").settle();
            assert_eq!(read(&target).as_deref(), Some("replacement"), "{}", messages(&h));
            assert_eq!(read(&source).as_deref(), Some("source"));
            let expected = if method == "edit" {
                "0 edits, 1 refused"
            } else {
                "1 of 1 failed"
            };
            assert!(messages(&h).contains(expected), "{}", messages(&h));
        }
    }
}

#[test]
fn an_expanded_link_that_is_retargeted_shows_the_new_directory_before_its_rows_act() {
    let Some(dir) = linked_directories("retarget") else {
        return;
    };
    let (mut h, gate) = gated_listing(&dir);
    scroll(&mut h, 1, "L -> A");
    h.keys("TAB").settle();
    scroll(&mut h, 1, "x");
    h.keys("d").settle();
    h.keys("C-x C-q").settle();
    retype(&mut h, "L -> ", "A", "B");
    let _ = gate.send(false);
    h.keys("C-c C-c").settle();
    assert_eq!(fs::read_link(dir.path("L")).expect("the link"), Path::new("B"));
    // The rows of A still show, but L/x is the directory in B now.
    scroll(&mut h, 1, "x");
    h.keys("D").settle();
    assert!(!h.screen().contains("Delete "), "{}", h.screen());
    let _ = gate.send(true);
    h.settle();
    assert!(
        line_text(&h, "x").contains("│d"),
        "x is a directory now: {}",
        h.screen()
    );
    assert!(
        !asks_to_delete(&mut h),
        "A/x was flagged, not B/x: {}",
        h.screen()
    );
    assert_eq!(read(&dir.path("B/x/kept")).as_deref(), Some("of B"));
}

#[test]
fn a_replacement_before_the_delete_or_trash_question_stays() {
    for trash in [false, true] {
        let dir = TestDir::new("stale-delete");
        let file = dir.file("x", "first");
        let mut h = listing(&dir, 24);
        if trash {
            eval(&mut h, "ned.opt.dir.delete_by_moving_to_trash = true");
        }
        fs::rename(&file, dir.path("away")).expect("keep the old inode in use");
        dir.file("x", "other");
        h.record_screens().keys(if trash { "D" } else { "d x" }).settle();
        assert!(h.screens().iter().all(|s| !s.contains(" x?")), "{}", h.screen());
        let log = messages(&h);
        assert!(log.contains(ned_platform::fs::REPLACED), "{log}");
        assert_eq!(read(&file).as_deref(), Some("other"));
    }
}

#[test]
fn a_refresh_drops_a_deletion_flag_when_another_file_took_the_name() {
    let dir = TestDir::new("replaced-file");
    let file = dir.file("x", "first");
    let mut h = listing(&dir, 24);
    h.keys("d").settle();
    assert!(line_text(&h, "x").starts_with(ned_dir::marks::FLAGGED));
    fs::rename(&file, dir.path("away")).expect("move the flagged file aside");
    dir.file("x", "replacement");
    h.keys("g").settle();
    assert!(listed(&h, "away").is_some(), "{}", h.screen());
    assert!(!line_text(&h, "x").starts_with(ned_dir::marks::FLAGGED));
    assert!(!asks_to_delete(&mut h), "{}", h.screen());
}

#[test]
fn an_edit_below_a_link_applies_to_the_file_shown_before_the_link_moves_on() {
    let Some(dir) = linked_directories("retarget-below") else {
        return;
    };
    let mut h = listing(&dir, 24);
    scroll(&mut h, 1, "L -> A");
    h.keys("TAB").settle();
    h.keys("C-x C-q").settle();
    retype(&mut h, "L -> ", "A", "B");
    retype(&mut h, " ", "x", "y");
    h.keys("C-c C-c").settle();
    assert!(messages(&h).contains("Applied 2 edits"), "{}", messages(&h));
    assert_eq!(read(&dir.path("A/y")).as_deref(), Some("of A"), "{}", h.screen());
    assert_eq!(read(&dir.path("B/x/kept")).as_deref(), Some("of B"));
    assert_eq!(fs::read_link(dir.path("L")).expect("the link"), Path::new("B"));
}

#[test]
fn a_name_emptied_below_a_link_that_moves_on_is_refused() {
    let Some(dir) = linked_directories("retarget-flag") else {
        return;
    };
    let mut h = listing(&dir, 24);
    scroll(&mut h, 1, "L -> A");
    h.keys("TAB").settle();
    h.keys("C-x C-q").settle();
    retype(&mut h, "L -> ", "A", "B");
    retype(&mut h, " ", "x", "");
    h.keys("C-c C-c").settle();
    assert!(
        messages(&h).contains("Applied 1 edits, 1 refused"),
        "{}",
        messages(&h)
    );
    assert!(!asks_to_delete(&mut h), "{}", h.screen());
}

fn edit_first_file_mode(h: &mut Harness, keys: &str) {
    eval(
        h,
        r#"local v = ned.view.current()
        for _, entry in ipairs(ned.dir.entries(v.buffer, 1, v.buffer:line_count())) do
            if entry.kind == "file" then
                v:set_selections({ entry.start + entry.cols.mode[1] + 1 })
                return
            end
        end
        error("no file in the listing")"#,
    );
    h.keys(keys).settle();
}

#[test]
fn a_permission_edit_follows_a_move_to_another_file_system() {
    use ned_platform::test_tools::{mode, set_mode};
    let other = Path::new("/dev/shm");
    if !other.is_dir() {
        return;
    }
    let dir = TestDir::new("edit-across");
    let source = dir.file("a", "source");
    set_mode(&source, 0o644).expect("initial mode");
    let into = ned_platform::fs::ops::private_dir(other, "edit-across").expect("second file system");
    let to = into.join("b");
    let mut h = listing(&dir, 24);
    h.keys("C-x C-q").settle();
    edit_first_file_mode(&mut h, "r w - - - - - - -");
    retype(&mut h, " ", "a", to.to_str().expect("destination name"));
    h.keys("C-c C-c").settle();
    let permissions = mode(&to);
    let contents = read(&to);
    fs::remove_dir_all(into).expect("clean up the destination");
    assert_eq!(permissions.expect("moved file"), Some(0o600), "{}", messages(&h));
    assert_eq!(contents.as_deref(), Some("source"));
    assert!(!source.exists());
}

#[test]
fn editing_one_permission_cannot_restore_permissions_removed_elsewhere() {
    use ned_platform::test_tools::{mode, set_mode};
    if ned_platform::RUNNING_ON_WINDOWS {
        return;
    }
    let dir = TestDir::new("stale-permissions");
    let file = dir.file("x", "first");
    set_mode(&file, 0o644).expect("initial mode");
    let mut h = listing(&dir, 24);
    h.keys("C-x C-q").settle();
    edit_first_file_mode(&mut h, "r w x");
    set_mode(&file, 0o600).expect("permissions changed while editing");
    h.keys("C-c C-c").settle();
    assert_eq!(
        mode(&file).expect("current mode"),
        Some(0o600),
        "{}",
        messages(&h)
    );
    assert!(
        messages(&h).contains("Applied 0 edits, 1 refused"),
        "{}",
        messages(&h)
    );
}

#[test]
fn a_permission_edit_leaves_a_replacement_file_alone() {
    use ned_platform::test_tools::mode;
    if ned_platform::RUNNING_ON_WINDOWS {
        return;
    }
    let dir = TestDir::new("stale-mode");
    let file = dir.file("x", "first");
    let mut h = listing(&dir, 24);
    h.keys("C-x C-q").settle();
    edit_first_file_mode(&mut h, "r w x - - - - - -");
    fs::rename(&file, dir.path("away")).expect("save the first file");
    dir.file("x", "replacement");
    let before = mode(&file).expect("its mode");
    h.keys("C-c C-c").settle();
    assert_eq!(mode(&file).expect("its mode"), before);
    assert!(
        messages(&h).contains("Applied 0 edits, 1 refused"),
        "{}",
        messages(&h)
    );
}

#[test]
fn permissions_edited_below_a_link_are_of_the_file_shown() {
    use ned_platform::test_tools::mode;
    let Some(dir) = linked_directories("retarget-mode") else {
        return;
    };
    if ned_platform::RUNNING_ON_WINDOWS {
        return; // Its listing shows no permissions to edit.
    }
    let before = mode(&dir.path("B/x")).expect("its mode");
    let mut h = listing(&dir, 24);
    scroll(&mut h, 1, "L -> A");
    h.keys("TAB").settle();
    h.keys("C-x C-q").settle();
    retype(&mut h, "L -> ", "A", "B");
    edit_first_file_mode(&mut h, "r w x - - - - - -");
    h.keys("C-c C-c").settle();
    assert_eq!(
        mode(&dir.path("A/x")).expect("its mode"),
        Some(0o700),
        "{}",
        h.screen()
    );
    assert_eq!(mode(&dir.path("B/x")).expect("its mode"), before);
}

#[test]
fn a_link_through_an_overwritten_link_loses_the_old_rows_and_flags() {
    for kind in [Kind::Move, Kind::Copy] {
        let Some(dir) = linked_directories("link-overwrite-chain") else {
            return;
        };
        assert!(ned_platform::test_tools::symlink_or_skip("L", dir.path("M")));
        assert!(ned_platform::test_tools::symlink_or_skip("B", dir.path("new")));
        let mut h = listing(&dir, 24);
        scroll(&mut h, 1, "M -> L");
        h.keys("TAB").settle();
        scroll(&mut h, 1, "x");
        h.keys("d").settle();
        run(&mut h, op(kind, vec![(dir.path("new"), dir.path("L"))], true));
        scroll(&mut h, 1, "x");
        h.keys("TAB").settle();
        assert!(listed(&h, "kept").is_some(), "{kind:?}: {}", h.screen());
        assert!(!asks_to_delete(&mut h), "{kind:?}: {}", h.screen());
    }
}

#[test]
fn moving_a_relative_link_does_not_flag_files_at_its_new_target() {
    let Some(dir) = linked_directories("move-relative-link") else {
        return;
    };
    dir.file("other/A/x/kept", "other");
    let mut h = listing(&dir, 24);
    for name in ["other", "L -> A"] {
        scroll(&mut h, 1, name);
        h.keys("TAB").settle();
    }
    scroll(&mut h, 1, "x");
    h.keys("d").settle();
    scroll(&mut h, 1, "L -> A");
    h.keys("C-x C-q C-d")
        .type_text("other/L")
        .keys("C-c C-c")
        .settle();
    assert_eq!(
        fs::read_link(dir.path("other/L")).expect("the link"),
        Path::new("A")
    );
    assert!(line_text(&h, "x").contains("│d"), "{}", h.screen());
    assert!(!asks_to_delete(&mut h), "{}", h.screen());
    assert_eq!(read(&dir.path("other/A/x/kept")).as_deref(), Some("other"));
}

#[test]
fn a_flag_follows_its_file_when_expanded_links_swap() {
    let Some(dir) = linked_directories("link-swap-flag") else {
        return;
    };
    assert!(ned_platform::test_tools::symlink_or_skip("B", dir.path("M")));
    let mut h = listing(&dir, 24);
    for name in ["M -> B", "L -> A"] {
        scroll(&mut h, 1, name);
        h.keys("TAB").settle();
    }
    scroll(&mut h, 1, "x");
    h.keys("d").settle();
    h.keys("C-x C-q").settle();
    for (old, new) in [("L -> A", "M"), ("M -> B", "L")] {
        scroll(&mut h, 1, old);
        h.keys("C-d").type_text(new).settle();
    }
    h.keys("C-c C-c").settle();
    assert_eq!(fs::read_link(dir.path("M")).expect("link"), Path::new("A"));
    h.keys("x").settle();
    assert!(h.screen().contains("Delete M/x?"), "{}", h.screen());
    h.keys("y").settle();
    assert!(!dir.path("A/x").exists());
    assert_eq!(read(&dir.path("B/x/kept")).as_deref(), Some("of B"));
}

#[test]
fn swapping_names_in_the_other_case_keeps_both_files() {
    for as_the_disk_is in [false, true] {
        let dir = TestDir::new("swap-case");
        dir.file("a", "first");
        dir.file("b", "second");
        let mut h = if as_the_disk_is {
            listing(&dir, 24)
        } else {
            case_insensitive_listing(&dir, true)
        };
        scroll(&mut h, 1, "a");
        h.record_screens()
            .keys("C-x C-q C-e DEL B C-n C-e DEL A C-c C-c")
            .settle();
        assert!(
            h.screens().iter().all(|s| !asks_to_overwrite(s)),
            "{}",
            h.screen()
        );
        assert_eq!(listed_names(&h), ["A", "B"]);
        assert_eq!(read(&dir.path("A")).as_deref(), Some("second"));
        assert_eq!(read(&dir.path("B")).as_deref(), Some("first"));
    }
}

#[test]
fn a_partial_rename_keeps_the_refused_names_and_reasons_in_messages() {
    let dir = TestDir::new("rename-refused");
    for name in ["a", "b", "c"] {
        dir.file(name, name);
    }
    let mut h = listing(&dir, 24);
    h.keys("C-x C-q").settle();
    for (old, new) in [("a", "shared"), ("b", "shared"), ("c", "d")] {
        retype(&mut h, " ", old, new);
    }
    h.keys("C-c C-c").settle();
    assert_eq!(read(&dir.path("d")).as_deref(), Some("c"));
    let log = messages(&h);
    let (before, _) = log.split_once("Applied 1 edits, 2 refused").expect("summary");
    for name in ["a", "b"] {
        let why = format!("{name} -> shared: Trying to rename 2 files to the same name");
        assert!(before.contains(&why), "{log}");
    }
    assert!(!log.contains("c -> d:"), "{log}");
}

#[test]
fn two_names_for_one_file_in_another_case_are_refused() {
    let dir = TestDir::new("same-case");
    for name in ["a", "b", "c"] {
        dir.file(name, name);
    }
    let mut h = case_insensitive_listing(&dir, true);
    h.keys("C-x C-q").settle();
    retype(&mut h, " ", "b", "z");
    retype(&mut h, " ", "a", "B");
    retype(&mut h, " ", "c", "b");
    h.record_screens().keys("C-c C-c").settle();
    assert!(
        messages(&h).contains("Applied 1 edits, 2 refused"),
        "{}",
        messages(&h)
    );
    assert!(h.screens().iter().all(|s| !asks_to_overwrite(s)));
    for (name, text) in [("a", "a"), ("c", "c"), ("z", "b")] {
        assert_eq!(read(&dir.path(name)).as_deref(), Some(text));
    }
}

#[test]
fn two_spellings_of_one_free_name_are_refused_on_a_disk_that_ignores_case() {
    let dir = TestDir::new("free-case");
    let a = dir.file("a", "first");
    let b = dir.file("b", "second");
    let mut h = case_insensitive_listing(&dir, true);
    h.keys("C-x C-q").settle();
    retype(&mut h, " ", "a", "Z");
    retype(&mut h, " ", "b", "z");
    h.record_screens().keys("C-c C-c").settle();
    assert!(h.screens().iter().all(|s| !asks_to_overwrite(s)));
    assert!(
        messages(&h).contains("Applied 0 edits, 2 refused"),
        "{}",
        messages(&h)
    );
    assert_eq!(read(&a).as_deref(), Some("first"));
    assert_eq!(read(&b).as_deref(), Some("second"));
}

#[test]
fn a_flag_for_a_file_replaced_in_the_same_commit_is_refused() {
    let dir = TestDir::new("flag-replaced");
    dir.file("a", "new");
    dir.file("b", "old");
    let mut h = listing(&dir, 24);
    h.keys("C-x C-q").settle();
    retype(&mut h, " ", "b", "");
    retype(&mut h, " ", "a", "b");
    h.keys("C-c C-c").settle();
    assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
    h.keys("y").settle();
    assert_eq!(read(&dir.path("b")).as_deref(), Some("new"));
    assert!(
        messages(&h).contains("Applied 1 edits, 1 refused"),
        "{}",
        messages(&h)
    );
    assert!(!asks_to_delete(&mut h));
}

#[test]
fn renaming_a_folder_can_make_two_edits_claim_the_same_name() {
    let dir = TestDir::new("folder-collision");
    dir.file("before/x", "inside");
    dir.file("z", "outside");
    let mut h = listing(&dir, 24);
    h.keys("TAB").settle();
    h.keys("C-x C-q").settle();
    retype(&mut h, " ", "before", "after");
    retype(&mut h, " ", "x", "y");
    retype(&mut h, " ", "z", "after/y");
    h.record_screens().keys("C-c C-c").settle();
    assert!(
        h.screens().iter().all(|s| !asks_to_overwrite(s)),
        "{}",
        h.screen()
    );
    assert_eq!(read(&dir.path("after/x")).as_deref(), Some("inside"));
    assert_eq!(read(&dir.path("z")).as_deref(), Some("outside"));
    assert!(!dir.path("after/y").exists());
    assert!(
        messages(&h).contains("Applied 1 edits, 2 refused"),
        "{}",
        messages(&h)
    );
}

#[test]
fn an_incomplete_directory_copy_drops_flags_on_files_it_replaced() {
    use ned_platform::fs::CopyOpts;

    struct Merge(Arc<dyn Vfs>, bool);
    impl Vfs for Merge {
        fn lstat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.lstat(path)
        }
        fn entry_ids(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<EntryId>>>> {
            self.0.entry_ids(paths)
        }
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.0.read(path)
        }
        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.stat(path)
        }
        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.0.list_dir(path)
        }
        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.0.save(p, data, request)
        }
        fn copy_cancellable(
            &self,
            from: &Path,
            to: &Path,
            opts: CopyOpts,
            cancel: CancelToken,
        ) -> BoxFuture<'_, io::Result<ned_platform::fs::Copied>> {
            let first = self.0.copy(&from.join("x"), &to.join("x"), opts);
            Box::pin(async move {
                first.await?;
                if self.1 {
                    cancel.cancel();
                    Err(io::ErrorKind::Interrupted.into())
                } else {
                    Err(io::Error::other("second copy failed"))
                }
            })
        }
    }

    for stop in [false, true] {
        let dir = TestDir::new("partial-merge");
        dir.file("new/x", "new");
        dir.file("new/y", "next");
        let x = dir.file("old/x", "old");
        let mut h = listing_with_vfs(&dir, Arc::new(move |inner| Arc::new(Merge(inner, stop))));
        scroll(&mut h, 1, "old");
        h.keys("TAB").settle();
        scroll(&mut h, 1, "x");
        h.keys("d").settle();
        run(
            &mut h,
            op(Kind::Copy, vec![(dir.path("new"), dir.path("old"))], true),
        );
        assert_eq!(read(&x).as_deref(), Some("new"));
        assert!(!dir.path("old/y").exists());
        let result = if stop {
            "Copied 0 files, stopped; old is incomplete"
        } else {
            "1 of 1 failed"
        };
        assert!(messages(&h).contains(result), "{}", messages(&h));
        assert!(!asks_to_delete(&mut h), "{}", h.screen());
    }
}

fn rename_marked_by(h: &mut Harness, regexp: &str, to: &str) {
    h.keys("M-x dir.rename_regexp RET")
        .type_text(regexp)
        .keys("RET")
        .type_text(to)
        .keys("RET")
        .settle();
    h.record_screens().keys("!").settle();
}

fn rename_all_by(h: &mut Harness, regexp: &str, to: &str) {
    h.keys("t").settle();
    rename_marked_by(h, regexp, to);
    assert!(
        h.screens().iter().all(|s| !s.contains("Overwrite")),
        "{}",
        h.screen()
    );
}

fn contents(dir: &Path) -> Vec<(String, Option<String>)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .expect("the directory")
        .map(|entry| entry.expect("an entry"))
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                read(&entry.path()),
            )
        })
        .collect();
    files.sort();
    files
}

fn as_named(names: &[&str]) -> Vec<(String, Option<String>)> {
    names
        .iter()
        .map(|name| ((*name).to_owned(), Some((*name).to_owned())))
        .collect()
}

#[test]
fn a_directory_that_is_not_renamed_keeps_a_regexp_rename_out_of_its_namesake() {
    for (answer, says) in [
        ("n", "Moved 2 files, 1 skipped"),
        ("y", "Move: 1 of 3 failed (1-2: "),
    ] {
        let dir = TestDir::new("regexp-other-directory");
        for name in ["3-4", "4-3"] {
            dir.file(&format!("1-2/{name}"), name);
            dir.file(&format!("2-1/{name}"), name);
        }
        let mut h = listing(&dir, 24);
        scroll(&mut h, 1, "1-2");
        h.keys("TAB").settle();
        h.keys("m m m").settle();
        rename_marked_by(&mut h, r"^(\d)-(\d)$", r"\2-\1");
        assert!(h.screen().contains("Overwrite '2-1'?"), "{}", h.screen());
        h.keys(answer).settle();
        assert_eq!(
            contents(&dir.path("2-1")),
            as_named(&["3-4", "4-3"]),
            "nobody marked these"
        );
        let swapped =
            [("3-4", "4-3"), ("4-3", "3-4")].map(|(name, text)| (name.to_owned(), Some(text.to_owned())));
        assert_eq!(contents(&dir.path("1-2")), swapped, "{}", messages(&h));
        assert!(messages(&h).contains(says), "{}", messages(&h));
    }
}

#[test]
fn regexp_rename_can_overwrite_another_link_to_an_earlier_move() {
    let dir = TestDir::new("regexp-hard-link");
    let first = dir.file("a.old", "first");
    dir.file("b.old", "second");
    dir.file("a", "old");
    fs::hard_link(&first, dir.path("b")).expect("another name");
    let mut h = listing(&dir, 24);
    h.keys("t").settle();
    rename_marked_by(&mut h, r"\.old$", "");
    assert!(h.screen().contains("Overwrite 'a'?"), "{}", h.screen());
    h.keys("!").settle();
    assert_eq!(read(&dir.path("a")).as_deref(), Some("first"));
    assert_eq!(
        read(&dir.path("b")).as_deref(),
        Some("second"),
        "{}",
        messages(&h)
    );
    assert!(!first.exists() && !dir.path("b.old").exists());
}

#[test]
fn a_regexp_rename_of_two_files_to_one_name_leaves_both() {
    let dir = TestDir::new("regexp-one-name");
    let names = ["1-2", "1-2x", "2-1"];
    for name in names {
        dir.file(name, name);
    }
    let mut h = listing(&dir, 24);
    h.keys("t").settle();
    rename_marked_by(&mut h, r"^(\d)-(\d)x?$", r"\2-\1");
    assert!(h.screen().contains("Overwrite '"), "{}", h.screen());
    h.keys("n").settle();
    assert_eq!(contents(&dir.path("")), as_named(&names), "{}", messages(&h));
    assert!(
        messages(&h).contains("2 of 3 failed (1-2: Trying to rename 2 files to the same name), 1 skipped"),
        "{}",
        messages(&h)
    );
}

/// Only moves without overwrite consult `fails` and wait on the gate.
fn listing_with_moves(
    dir: &TestDir,
    fails: fn(&str, &str) -> bool,
) -> (Harness, tokio::sync::watch::Sender<bool>) {
    struct Moves(
        Arc<dyn Vfs>,
        fn(&str, &str) -> bool,
        tokio::sync::watch::Receiver<bool>,
    );
    impl Vfs for Moves {
        fn entry_ids(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<EntryId>>>> {
            self.0.entry_ids(paths)
        }
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.0.read(path)
        }
        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.stat(path)
        }
        fn lstat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.lstat(path)
        }
        fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
            self.0.lstat_many(paths)
        }
        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.0.list_dir(path)
        }
        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.0.save(p, data, request)
        }
        fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.0.rename(from, to)
        }
        fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
            let name = |path: &Path| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            };
            let fails = (self.1)(&name(from), &name(to));
            let mut open = self.2.clone();
            let (from, to) = (from.to_owned(), to.to_owned());
            Box::pin(async move {
                let _ = open.wait_for(|open| *open).await;
                if fails {
                    return Err(io::Error::other("move failed"));
                }
                self.0.move_new(&from, &to).await
            })
        }
    }
    let (gate, open) = tokio::sync::watch::channel(true);
    let layer: VfsLayer = Arc::new(move |inner| Arc::new(Moves(inner, fails, open.clone())));
    (listing_with_vfs(dir, layer), gate)
}

#[test]
fn a_watch_displacing_point_during_a_move_respects_later_navigation() {
    use ned_platform::watch::{ChangeKind, FsBatch, FsChange};

    for navigate in [true, false] {
        let dir = TestDir::new("move-point");
        for name in ["a", "b", "c", "first"] {
            dir.file(name, name);
        }
        let (mut h, gate) = listing_with_moves(&dir, |_, _| false);
        scroll(&mut h, 1, "a");
        // The overwrite finishes immediately. Only the second move waits.
        gate.send(false).expect("hold move");
        let mut moves = op(
            Kind::Move,
            vec![
                (dir.path("a"), dir.path("first")),
                (dir.path("b"), dir.path("last")),
            ],
            true,
        );
        h.update(|cx| {
            let ed = cx.editor();
            let view = selected(ed);
            moves.view = Some(view);
            moves.origin = Some(ed.views[view].buffer);
            ops::enqueue(cx, moves)
        });
        assert!(!dir.path("a").exists() && dir.path("b").exists());
        h.core().services().watch.inject(FsBatch {
            changes: vec![FsChange {
                path: dir.path("a"),
                kind: ChangeKind::Removed,
            }],
            rescan: false,
        });
        h.settle();
        assert!(listed(&h, "a").is_none());
        if navigate {
            scroll(&mut h, 1, "c");
        }
        gate.send(true).expect("release move");
        h.settle();
        assert_eq!(on_name(&h), if navigate { "c" } else { "last" });
    }
}

#[test]
fn cancelling_a_name_edit_during_a_swap_keeps_visits_with_their_files() {
    let dir = TestDir::new("edit-cancel-swap");
    let a = dir.file("a", "first");
    let b = dir.file("b", "second");
    dir.file("c", "third");
    dir.file("d", "fourth");
    dir.file("e", "fifth");
    let (mut h, gate) = listing_with_moves(&dir, |_, _| false);
    let first = visit(&mut h, &a);
    let second = visit(&mut h, &b);
    scroll(&mut h, 1, "a");
    // Two swaps and a deletion flag. Stop during the first move to a temporary name.
    h.keys("C-x C-q C-e DEL b C-n C-e DEL a C-n C-e DEL d C-n C-e DEL c C-n C-e DEL");
    gate.send(false).expect("hold move");
    let readers = gate.receiver_count();
    h.keys("C-c C-c");
    h.wait_for(|_| gate.receiver_count() > readers, Duration::from_secs(5))
        .expect("staging the first swap");
    h.update(|cx| ops::cancel_writes(cx.editor()));
    gate.send(true).expect("release move");
    h.settle();
    assert_eq!(read(&a).as_deref(), Some("second"), "{}", messages(&h));
    assert_eq!(read(&b).as_deref(), Some("first"));
    h.update(|cx| {
        assert_eq!(cx.editor().buffers.visiting(&b), Some(first));
        assert_eq!(cx.editor().buffers.visiting(&a), Some(second));
    });
    assert_eq!(read(&dir.path("c")).as_deref(), Some("third"));
    assert_eq!(read(&dir.path("d")).as_deref(), Some("fourth"));
    assert!(
        messages(&h).contains("Applied 2 edits, 3 refused"),
        "{}",
        messages(&h)
    );
    assert!(!asks_to_delete(&mut h));
}

#[test]
fn a_regexp_swap_that_cannot_end_puts_the_file_back_or_names_it() {
    let swap = |fails| {
        let dir = TestDir::new("regexp-half-swap");
        for name in ["ab", "ba"] {
            dir.file(name, name);
        }
        let (mut h, _gate) = listing_with_moves(&dir, fails);
        h.keys("t").settle();
        rename_marked_by(&mut h, r"^([ab])([ab])$", r"\2\1");
        (dir, h)
    };
    // The failed move leaves `ba` in place, so overwriting it needs consent.
    let (dir, mut h) = swap(|from, _| from == "ba");
    assert!(h.screen().contains("Overwrite 'ba'?"), "{}", h.screen());
    h.keys("n").settle();
    assert_eq!(
        contents(&dir.path("")),
        as_named(&["ab", "ba"]),
        "{}",
        messages(&h)
    );

    // The first name is taken by the time the last step fails.
    let (dir, h) = swap(|_, to| to == "ba");
    let left = dir.path(".#wdired-ab-0");
    assert_eq!(read(&left).as_deref(), Some("ab"));
    let says = format!("(ab: Move to {}: ", ned_platform::path::shown(&dir.path("ba")));
    assert!(messages(&h).contains(&says), "{}", messages(&h));
    let says = format!("file left at {}", ned_platform::path::shown(&left));
    assert!(messages(&h).contains(&says), "{}", messages(&h));
}

#[test]
fn retrying_a_temporary_name_must_not_move_a_replacement_file() {
    let dir = TestDir::new("swap-retry");
    dir.file("ab", "first");
    dir.file("ba", "second");
    let (mut h, gate) = listing_with_moves(&dir, |_, _| false);
    h.keys("t").settle();
    gate.send(false).expect("hold the temporary move");
    rename_marked_by(&mut h, r"^(.)(.)$", r"\2\1");

    dir.file(".#wdired-ab-0", "occupied");
    fs::rename(dir.path("ab"), dir.path("original")).expect("keep the old source");
    dir.file("ab", "replacement");
    gate.send(true).expect("release the move");
    h.settle();

    assert_eq!(
        read(&dir.path("ab")).as_deref(),
        Some("replacement"),
        "{}",
        messages(&h)
    );
    assert_eq!(read(&dir.path("ba")).as_deref(), Some("second"));
    assert_eq!(read(&dir.path(".#wdired-ab-0")).as_deref(), Some("occupied"));
    assert_eq!(contents(&dir.path("")).len(), 4);
}

#[test]
fn a_regexp_rename_stopped_in_a_swap_ends_the_swap_first() {
    let dir = TestDir::new("regexp-stopped-swap");
    for name in ["ab", "ba", "cd", "dc"] {
        dir.file(name, name);
    }
    let (mut h, gate) = listing_with_moves(&dir, |_, _| false);
    h.keys("t").settle();
    let _ = gate.send(false);
    rename_marked_by(&mut h, r"^(.)(.)$", r"\2\1");
    h.update(ops::cancel_all);
    let _ = gate.send(true);
    h.settle();
    assert_eq!(read(&dir.path("ab")).as_deref(), Some("ba"), "{}", messages(&h));
    assert_eq!(read(&dir.path("ba")).as_deref(), Some("ab"));
    assert_eq!(read(&dir.path("cd")).as_deref(), Some("cd"));
    assert_eq!(fs::read_dir(&dir.0).expect("listing").count(), 4);
    assert!(
        messages(&h).contains("Moved 2 files, stopped"),
        "{}",
        messages(&h)
    );
}

#[test]
fn stopping_at_a_conflict_in_a_failed_cycle_restores_the_staged_file() {
    for cancel_queue in [false, true] {
        let dir = TestDir::new("regexp-abort-cycle");
        let names = ["abc", "bca", "cab"];
        for name in names {
            dir.file(name, name);
        }
        let (mut h, _gate) = listing_with_moves(&dir, |from, _| from == "cab");
        h.keys("t").settle();
        rename_marked_by(&mut h, r"^(.)(..)$", r"\2\1");
        assert!(h.screen().contains("Overwrite 'cab'?"), "{}", h.screen());
        if cancel_queue {
            h.update(ops::cancel_all);
        } else {
            h.keys("C-g");
        }
        h.settle();
        assert_eq!(contents(&dir.path("")), as_named(&names), "{}", messages(&h));
        assert!(messages(&h).contains("stopped"), "{}", messages(&h));
        assert!(!h.update(|cx| ops::busy(cx.editor())));
    }
}

#[test]
fn a_regexp_rename_of_a_directory_and_a_file_in_it_renames_both() {
    let dir = TestDir::new("regexp-nested");
    dir.file("old-dir/old-file", "kept");
    let mut h = listing(&dir, 24);
    h.keys("TAB").settle();
    rename_all_by(&mut h, "^old", "new");
    assert_eq!(
        read(&dir.path("new-dir/new-file")).as_deref(),
        Some("kept"),
        "{}",
        messages(&h)
    );
    assert!(messages(&h).contains("Moved 2 files"), "{}", messages(&h));
}

#[test]
fn moving_or_deleting_a_directory_and_a_file_in_it_does_both() {
    let dir = TestDir::new("nested-items");
    let folder = dir.path("folder");
    let file = dir.file("folder/file", "kept");
    fs::create_dir(dir.path("to")).expect("a target");
    let mut h = listing(&dir, 24);
    let items = vec![
        (folder.clone(), dir.path("to/folder")),
        (file.clone(), dir.path("to/file")),
    ];
    run(&mut h, op(Kind::Move, items, false));
    assert_eq!(
        read(&dir.path("to/file")).as_deref(),
        Some("kept"),
        "{}",
        messages(&h)
    );
    assert!(dir.path("to/folder").is_dir());
    dir.file("folder/file", "");
    let mut delete = delete_op(&folder);
    let child = delete_op(&file);
    delete.items.extend(child.items);
    delete.seen.extend(child.seen);
    run(&mut h, delete);
    assert!(
        messages(&h).contains("Deleted 1 file, 1 directory"),
        "{}",
        messages(&h)
    );
    assert!(!folder.exists());
}

#[test]
fn deleting_a_parent_does_not_remove_a_child_that_failed_its_identity_check() {
    let dir = TestDir::new("nested-replacement");
    let file = dir.file("folder/file", "first");
    let child = delete_op(&file);
    fs::rename(&file, dir.path("away")).expect("move the first file aside");
    dir.file("folder/file", "replacement");
    let mut delete = delete_op(&dir.path("folder"));
    delete.items.extend(child.items);
    delete.seen.extend(child.seen);
    let mut h = listing(&dir, 24);
    run(&mut h, delete);
    assert_eq!(read(&file).as_deref(), Some("replacement"), "{}", messages(&h));
    assert!(messages(&h).contains("1 of 2 failed"), "{}", messages(&h));
}

#[test]
fn editing_a_name_onto_another_link_of_the_same_file_is_refused() {
    let dir = TestDir::new("edit-hard-link");
    let a = dir.file("a", "kept");
    let b = dir.path("b");
    fs::hard_link(&a, &b).expect("another link");
    let mut h = listing(&dir, 24);
    let buf = h
        .core()
        .read(|r| r.editor().views.get(selected(r.editor())).expect("a view").buffer);
    let buf = buf.expect("the core is free");
    scroll(&mut h, 1, "a");
    h.keys("m").settle();
    h.keys("C-x C-q").settle();
    retype(&mut h, " ", "a", "tmp");
    retype(&mut h, " ", "tmp", "b");
    h.keys("C-c C-c").settle();
    assert!(!asks_to_overwrite(&h.screen()), "{}", h.screen());
    assert!(
        messages(&h).contains("Applied 0 edits, 1 refused"),
        "{}",
        messages(&h)
    );
    assert!(a.exists() && b.exists());
    assert_eq!(h.update(|cx| ned_dir::buffer::marked(cx.editor(), buf)), [a]);
}
