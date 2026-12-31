// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the test makes its fixtures on its own thread, not on the core"
)]

mod support;

mod archive {
    use std::cell::RefCell;
    use std::fs;
    use std::future::Future;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use futures_util::future::BoxFuture;
    use ned_app::assemble::ServiceOverrides;
    use ned_app::headless::{Harness, HarnessOpts};
    use ned_base::CancelToken;
    use ned_core::AsyncCx;
    use ned_core::list::Visit;
    use ned_dir::archive::index::Format;
    use ned_dir::archive::{listing, member};
    use ned_platform::fs::vfs::SeekRead;
    use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};
    use rustc_hash::FxHashSet;

    use crate::support::screen::{asks_to_overwrite, rows_joined};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> TestDir {
            let path = std::env::temp_dir().join(format!("ned-archive-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("a directory");
            TestDir(path)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tar_gz(path: &Path, files: &[(&str, &[u8], u32)]) {
        let mut b = tar::Builder::new(Vec::new());
        for (name, data, mode) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(*mode);
            h.set_mtime(1_700_000_000);
            h.set_cksum();
            b.append_data(&mut h, name, *data).expect("a member");
        }
        let tar = b.into_inner().expect("the tar");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).expect("compressed");
        fs::write(path, gz.finish().expect("the gzip")).expect("the archive");
    }

    fn tar_of(path: &Path, files: &[(&str, &[u8])], links: &[(&str, &str)]) {
        let mut b = tar::Builder::new(Vec::new());
        for (name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_mtime(1_700_000_000);
            h.set_cksum();
            b.append_data(&mut h, name, *data).expect("a member");
        }
        for (name, target) in links {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Link);
            h.set_size(0);
            h.set_mode(0o644);
            b.append_link(&mut h, name, target).expect("a link");
        }
        fs::write(path, b.into_inner().expect("the tar")).expect("the archive");
    }

    fn has_buffer(h: &Harness, name: &str) -> bool {
        h.core()
            .read(|r| r.editor().buffers.by_name(name).is_some())
            .expect("the core is free")
    }

    fn visit(h: &mut Harness, path: &Path, format: Format) -> bool {
        let path = path.to_path_buf();
        let visited = finish(h, move |core| async move {
            listing::visit(&core, &path, format, Visit::Here).await.is_ok()
        });
        h.settle();
        visited == Some(true)
    }

    fn open(h: &mut Harness, buf: &str, name: &str) {
        let text = h.buffer(buf);
        point_at(h, name_at(&text, name));
        h.keys("RET").settle();
    }

    fn name_at(text: &str, name: &str) -> usize {
        text.find(&format!(" {name}\n")).expect("a line of the name") + 1
    }

    fn point_at(h: &mut Harness, at: usize) {
        h.update(|cx| {
            let ed = cx.editor();
            let view = ned_core::list::target::selected_window(ed).expect("a window");
            if let Some(v) = ed.views.get_mut(view) {
                let primary = v.sels.primary_index();
                v.sels.set(primary, ned_text::Selection::at(at));
            }
        });
    }

    #[test]
    fn extraction_writes_the_members_and_keeps_what_it_is_told_to() {
        let dir = TestDir::new("extract");
        let archive = dir.path("t.tar.gz");
        tar_gz(
            &archive,
            &[
                ("docs/run.sh", b"#!/bin/sh\n", 0o750),
                ("docs/b.txt", b"new\n", 0o644),
                ("docs/open.sh", b"x\n", 0o4777),
            ],
        );
        let out = dir.path("out");
        fs::create_dir_all(&out).expect("the target");
        fs::write(out.join("b.txt"), "old\n").expect("a file there");
        let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
        let written = extract(
            &mut h,
            (&archive, Format::TarGz),
            &out,
            &["docs/run.sh", "docs/b.txt", "docs/open.sh"],
            &["b.txt"],
        );
        assert_eq!(written, Some(Ok(2)), "two members written, one kept");
        assert_eq!(
            fs::read_to_string(out.join("run.sh")).ok().as_deref(),
            Some("#!/bin/sh\n")
        );
        // Windows files have no permission bits to restore (no mode there).
        let mode = |name: &str| ned_platform::test_tools::mode(&out.join(name)).expect("written");
        if let Some(mode) = mode("run.sh") {
            assert_eq!(
                mode & 0o777,
                0o750 & !ned_platform::umask(),
                "the member's permission bits"
            );
        }
        if let Some(open) = mode("open.sh") {
            assert_eq!(
                open & 0o7777,
                0o777 & !ned_platform::umask(),
                "set-id bits dropped, the umask applied, as tar does for a user"
            );
        }
        assert_eq!(
            fs::read_to_string(out.join("b.txt")).ok().as_deref(),
            Some("old\n"),
            "kept"
        );
    }

    fn finish<T: 'static, F: Future<Output = T> + 'static>(
        h: &mut Harness,
        start: impl FnOnce(AsyncCx) -> F + 'static,
    ) -> Option<T> {
        let slot = Rc::new(RefCell::new(None));
        let put = Rc::clone(&slot);
        h.run("finish", move |core| async move {
            let out = start(core).await;
            *put.borrow_mut() = Some(out);
        });
        let _ = h.wait_for(|_| slot.borrow().is_some(), Duration::from_secs(30));
        slot.take()
    }

    /// Extract by basename, skipping destination names in `kept`.
    fn extract(
        h: &mut Harness,
        (archive, format): (&Path, Format),
        into: &Path,
        paths: &[&str],
        kept: &[&str],
    ) -> Option<Result<usize, String>> {
        let (path, into) = (archive.to_path_buf(), into.to_path_buf());
        let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
        let keep: FxHashSet<PathBuf> = kept.iter().map(|k| into.join(k)).collect();
        finish(h, move |core| async move {
            let cancel = CancelToken::detached();
            let index = member::read_index(&core, &path, format, &cancel)
                .await
                .map_err(|err| ned_core::CmdError::from(err).to_string())?;
            let items = paths
                .iter()
                .map(|p| member::Extract {
                    member: index.get(p).expect("a member").clone(),
                    to: into.join(p.rsplit('/').next().unwrap_or(p)),
                })
                .filter(|item| !keep.contains(&item.to))
                .collect();
            member::extract(
                &core,
                (&path, format),
                (member::Directory::Chosen(&into), &index),
                items,
                &member::Approved::default(),
                &cancel,
            )
            .await
            .map_err(|err| err.to_string())
        })
    }

    #[test]
    fn hard_links_open_and_extract_with_their_targets_bytes() {
        let dir = TestDir::new("hardlink");
        let archive = dir.path("h.tar");
        tar_of(
            &archive,
            &[("orig.txt", b"payload\n")],
            &[("twin.txt", "orig.txt")],
        );
        let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
        assert!(visit(&mut h, &archive, Format::Tar));
        let text = h.buffer("h.tar/");
        let twin = text.lines().find(|l| l.ends_with(" twin.txt")).expect("listed");
        assert!(
            twin.contains(" 8 "),
            "a hard link shows its target's size: {twin}"
        );
        open(&mut h, "h.tar/", "twin.txt");
        assert_eq!(h.buffer("twin.txt (h.tar)"), "payload\n");

        let out = dir.path("out");
        let written = extract(&mut h, (&archive, Format::Tar), &out, &["twin.txt"], &[]);
        assert_eq!(written, Some(Ok(1)));
        assert_eq!(
            fs::read_to_string(out.join("twin.txt")).ok().as_deref(),
            Some("payload\n"),
            "not an empty file"
        );
        let both = dir.path("both");
        let names = ["twin.txt", "orig.txt"];
        assert_eq!(
            extract(&mut h, (&archive, Format::Tar), &both, &names, &[]),
            Some(Ok(2))
        );
        let time = fs::metadata(both.join("twin.txt"))
            .expect("twin")
            .modified()
            .expect("mtime");
        assert_eq!(ned_platform::time::unix_seconds(time), 1_700_000_000);
        fs::write(both.join("orig.txt"), "edited").expect("rewrite first extraction");
        assert_eq!(fs::read(both.join("twin.txt")).expect("first link"), b"edited");
        let archive = dir.path("updated.tar");
        tar_of(&archive, &[("orig.txt", b"updated")], &[("twin.txt", "orig.txt")]);
        assert!(visit(&mut h, &archive, Format::Tar));
        h.keys("m m M-x archive.extract RET")
            .type_text("both")
            .keys("RET")
            .settle();
        assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
        answer_overwrite(&mut h, "y");
        for name in names {
            assert_eq!(fs::read(both.join(name)).expect("updated"), b"updated");
        }
        fs::write(both.join("orig.txt"), "changed").expect("rewrite target");
        assert_eq!(fs::read(both.join("twin.txt")).expect("read link"), b"changed");
    }

    fn write_as(h: &mut Harness, name: &str) {
        h.keys("M-x file.write RET").type_text(name).keys("RET").settle();
    }

    #[test]
    fn save_as_refuses_raw_members_and_keeps_the_encoding_of_decoded_members() {
        let dir = TestDir::new("save-as");
        let archive = dir.path("backup.tar");
        let utf16 = b"\xff\xfeA\0\r\0\n\0B\0\r\0\n\0C\0\r\0\n\0D\0\n\0";
        tar_of(&archive, &[("raw", b"Ger\xe4t"), ("wide", utf16)], &[]);
        let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
        let write = |h: &mut Harness, name: &str| {
            assert!(visit(h, &archive, Format::Tar));
            open(h, "backup.tar/", name);
            write_as(h, "copy");
        };
        write(&mut h, "raw");
        let said = h.echo().unwrap_or_default();
        assert!(said.contains("Extract"), "{said}");
        assert!(!dir.path("copy").exists());

        write(&mut h, "wide");
        assert_eq!(fs::read(dir.path("copy")).expect("saved bytes"), utf16);
    }

    #[test]
    fn an_edited_member_asks_before_discard_and_saves_with_its_line_endings() {
        let dir = TestDir::new("edited-member");
        let archive = dir.path("source.tar");
        tar_of(&archive, &[("note.txt", b"one\r\ntwo\r\n")], &[]);
        let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
        assert!(visit(&mut h, &archive, Format::Tar));
        open(&mut h, "source.tar/", "note.txt");
        h.keys("C-x C-q")
            .type_text("my ")
            .keys("M-x buffer.kill_current RET")
            .settle();
        assert!(h.screen().contains("kill anyway"), "{}", h.screen());
        h.keys("n").settle();
        h.keys("C-x C-s").settle();
        // A long directory can scroll the label off the screen.
        assert!(
            h.buffer("Minibuf-1").starts_with("Write file: "),
            "{}",
            h.screen()
        );
        h.type_text("copy.txt").keys("RET").settle();
        assert_eq!(
            fs::read(dir.path("copy.txt")).expect("saved bytes"),
            b"my one\r\ntwo\r\n"
        );
    }

    #[test]
    fn reopening_a_member_never_reuses_a_saved_copy() {
        let dir = TestDir::new("repeat-export");
        let archive = dir.path("again.tar");
        let utf16 = b"\xff\xfeX\0\n\0";
        tar_of(&archive, &[("note", utf16)], &[]);
        let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
        for name in ["first", "second", "third"] {
            assert!(visit(&mut h, &archive, Format::Tar));
            if name == "third" {
                h.keys("g").settle();
            }
            open(&mut h, "again.tar/", "note");
            assert!(has_buffer(&h, "note (again.tar)"));
            write_as(&mut h, name);
            assert_eq!(fs::read(dir.path(name)).expect("saved bytes"), utf16);
            if name == "first" {
                let copy = h.update(|cx| {
                    let ed = cx.editor();
                    let b = ed.buffers.by_name("first").expect("first copy");
                    ed.buffers.get_mut(b).expect("saved buffer").set_read_only(false);
                    b
                });
                finish(&mut h, move |core| async move {
                    ned_core::files::encoding::set_encoding(&core, copy, "UTF-8", &CancelToken::never()).await
                })
                .expect("conversion finished")
                .expect("new encoding");
            }
        }
        assert!(has_buffer(&h, "first") && has_buffer(&h, "second"));
    }

    #[test]
    fn hex_mode_distinguishes_raw_member_escapes_from_literal_text() {
        let dir = TestDir::new("raw-hex");
        let archive = dir.path("raw.tar");
        let literal = br"Ger\344t";
        tar_of(&archive, &[("note", b"Ger\xe4t"), ("literal", literal)], &[]);
        let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
        assert!(visit(&mut h, &archive, Format::Tar));
        open(&mut h, "raw.tar/", "note");
        h.keys("M-x hex.mode RET").settle();
        let said = h.echo().unwrap_or_default();
        assert!(said.contains("raw view") && said.contains("Extract"), "{said}");
        assert!(!has_buffer(&h, "note (raw.tar) (hex)"));
        write_as(&mut h, "copy");
        assert!(!dir.path("copy").exists());

        assert!(visit(&mut h, &archive, Format::Tar));
        open(&mut h, "raw.tar/", "literal");
        h.keys("M-x hex.mode RET").settle();
        assert!(has_buffer(&h, "literal (raw.tar) (hex)"));
        write_as(&mut h, "copy");
        assert_eq!(fs::read(dir.path("copy")).expect("hex bytes"), literal);
    }

    #[test]
    fn extracting_a_sparse_tar_keeps_the_holes_on_disk() {
        use ned_platform::test_tools::allocated_bytes;
        use std::io::{Seek, SeekFrom};

        let dir = TestDir::new("sparse-blocks");
        let archive = dir.path("sparse.tar");
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_mode(0o644);
        header.set_size(4);
        let hole = 4 << 20;
        let gnu = header.as_gnu_mut().expect("GNU header");
        gnu.set_real_size(hole + 4);
        gnu.sparse[0].set_offset(hole);
        gnu.sparse[0].set_length(4);
        builder
            .append_data(&mut header, "data", &b"tail"[..])
            .expect("sparse");
        fs::write(&archive, builder.into_inner().expect("tar")).expect("file");
        let mut h = Harness::new(HarnessOpts::default()).expect("harness");
        let out = dir.path("out");
        assert_eq!(
            extract(&mut h, (&archive, Format::Tar), &out, &["data"], &[]),
            Some(Ok(1))
        );
        let path = out.join("data");
        let bytes = fs::read(&path).expect("data");
        let (zeros, tail) = bytes.split_at(hole as usize);
        assert!(zeros.iter().all(|&byte| byte == 0));
        assert_eq!(tail, b"tail");
        if let Some(used) = allocated_bytes(&path).expect("metadata") {
            // Compare with a hole made directly on this volume. Some volumes allocate the gap.
            let probe = out.join("probe");
            let mut file = fs::File::create(&probe).expect("probe");
            file.seek(SeekFrom::Start(hole)).expect("seek");
            file.write_all(b"tail").expect("write");
            drop(file);
            let direct = allocated_bytes(&probe).expect("metadata").expect("block count");
            assert!(
                used <= direct,
                "{used} disk bytes extracted, {direct} with a direct seek"
            );
        }
    }

    #[test]
    fn refreshing_reopens_the_member_even_with_the_same_timestamp_and_length() {
        let dir = TestDir::new("same-stamp");
        let path = dir.path("again.tar");
        tar_of(&path, &[("page", b"old text")], &[]);
        let date = fs::metadata(&path).expect("metadata").modified().expect("mtime");
        let mut h = Harness::new(HarnessOpts::default()).expect("harness");
        assert!(visit(&mut h, &path, Format::Tar));
        open(&mut h, "again.tar/", "page");
        assert!(h.screen().contains("old text"));
        assert!(visit(&mut h, &path, Format::Tar));
        tar_of(&path, &[("page", b"new text")], &[]);
        ned_platform::test_tools::set_modified(&path, date).expect("same mtime");
        h.record_screens().keys("g").settle();
        open(&mut h, "again.tar/", "page");
        assert!(h.screen().contains("new text"), "{}", h.screen());
        assert_eq!(h.buffer("page (again.tar)"), "old text");
        assert!(h.screens().iter().all(|s| !s.contains("old text")));
    }

    #[test]
    fn an_archive_rewritten_since_its_listing_is_refused_then_read_again() {
        let dir = TestDir::new("stale");
        let archive = dir.path("s.tar");
        tar_of(&archive, &[("a.txt", b"AAAA"), ("b.txt", b"BBBB")], &[]);
        let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
        assert!(visit(&mut h, &archive, Format::Tar));
        tar_of(&archive, &[("b.txt", b"BBBB"), ("a.txt", b"AAAA")], &[]);
        ned_platform::test_tools::set_modified(
            &archive,
            std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        )
        .expect("a distinct timestamp");
        open(&mut h, "s.tar/", "a.txt");
        assert!(
            !has_buffer(&h, "a.txt (s.tar)"),
            "b.txt's bytes are not shown as a.txt"
        );
        let said = h.echo().unwrap_or_default();
        assert!(said.contains("changed since it was listed"), "{said}");

        assert!(
            visit(&mut h, &archive, Format::Tar),
            "a visit again reads the archive again"
        );
        open(&mut h, "s.tar/", "a.txt");
        assert_eq!(h.buffer("a.txt (s.tar)"), "AAAA");
    }

    #[test]
    fn extraction_checks_existing_components_and_dangling_targets() {
        let dir = TestDir::new("links");
        let path = dir.path("links.tar");
        tar_of(&path, &[("sub/a", b"a"), ("b", b"b")], &[]);
        let out = dir.path("out");
        let outside = dir.path("elsewhere");
        fs::create_dir_all(&out).expect("target");
        fs::create_dir_all(&outside).expect("other directory");
        if !ned_platform::test_tools::symlink_or_skip(&outside, out.join("sub"))
            || !ned_platform::test_tools::symlink_or_skip("missing", out.join("b"))
        {
            return;
        }
        let mut h = Harness::new(HarnessOpts::default()).expect("harness");
        assert!(visit(&mut h, &path, Format::Tar));
        let request = |h: &mut Harness, name: &str| {
            let text = h.buffer("links.tar/");
            point_at(h, name_at(&text, name));
            h.keys("M-x archive.extract RET")
                .type_text("out")
                .keys("RET")
                .settle();
        };
        request(&mut h, "sub");
        assert!(h.buffer("Messages").contains("Cannot write"), "{}", h.screen());
        assert!(!outside.join("a").exists());

        let target = out.join("missing");
        request(&mut h, "b");
        assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
        assert!(!target.try_exists().expect("check the link target"));
        h.keys("n").settle();
        assert!(h.buffer("Messages").contains("Kept 1 file in"), "{}", h.screen());
        assert_eq!(
            fs::read_link(out.join("b")).expect("still a link"),
            Path::new("missing")
        );
        assert!(!target.try_exists().expect("check the link target"));

        request(&mut h, "b");
        assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
        h.keys("y").settle();
        assert!(!out.join("b").is_symlink());
        assert_eq!(fs::read(out.join("b")).expect("replaced the link"), b"b");
        assert!(!target.try_exists().expect("check the link target"));
    }

    fn answer_overwrite(h: &mut Harness, answer: &str) {
        h.keys(answer);
        h.wait_for(
            |h| {
                let log = h.buffer("Messages");
                log.contains("Extracted") || log.contains("Cannot read") || log.contains("Cannot write")
            },
            Duration::from_secs(10),
        )
        .expect("extraction ended");
    }

    #[test]
    fn overwrite_consent_covers_only_the_names_seen_before_the_question() {
        for (format, answer) in [(Format::Tar, "n"), (Format::Tar, "y"), (Format::Program, "y")] {
            if format == Format::Program && !has_bsdtar() {
                continue;
            }
            let dir = TestDir::new("late-conflict");
            let archive = dir.path("files.tar");
            tar_of(&archive, &[("sub/a", b"new"), ("sub/b", b"unapproved")], &[]);
            let sub = dir.path("out/sub");
            fs::create_dir_all(&sub).expect("destination");
            fs::write(sub.join("a"), "old").expect("conflict");
            let mut h = if format == Format::Program {
                with_processes()
            } else {
                Harness::new(HarnessOpts::default()).expect("harness")
            };
            assert!(visit(&mut h, &archive, format));
            let text = h.buffer("files.tar/");
            point_at(&mut h, name_at(&text, "sub"));
            h.keys("M-x archive.extract RET").type_text("out").keys("RET");
            assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
            h.record_screens().advance(Duration::from_secs(1));
            for screen in h.screens() {
                assert!(asks_to_overwrite(&screen), "{screen}");
            }
            assert!(!has_buffer(&h, "Messages") || !h.buffer("Messages").contains("Extracting sub"));
            fs::write(sub.join("b"), "late").expect("new arrival");
            answer_overwrite(h.record_screens(), answer);
            assert_eq!(fs::read_to_string(sub.join("b")).expect("late"), "late");
            assert_eq!(
                fs::read_to_string(sub.join("a")).expect("first"),
                if answer == "y" { "new" } else { "old" }
            );
            if format == Format::Tar {
                assert!(h.buffer("Messages").contains("Cannot write"), "{}", h.screen());
                assert!(
                    h.screens()
                        .iter()
                        .all(|s| !rows_joined(s).contains("Extracted sub"))
                );
            }
        }
    }

    #[test]
    fn an_overwrite_answer_does_not_cover_a_replaced_member() {
        for format in [Format::Tar, Format::Program] {
            if format == Format::Program && !has_bsdtar() {
                continue;
            }
            let dir = TestDir::new("changed-conflict");
            let archive = dir.path("files.tar");
            tar_of(&archive, &[("a", b"archived")], &[]);
            let out = dir.path("out");
            fs::create_dir(&out).expect("destination");
            let file = out.join("a");
            fs::write(&file, "old").expect("original");
            let mut h = with_processes();
            assert!(visit(&mut h, &archive, format));
            h.keys("M-x archive.extract RET")
                .type_text("out")
                .keys("RET")
                .settle();
            assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
            fs::rename(&file, dir.path("previous")).expect("move original");
            fs::write(&file, "new").expect("replacement");
            answer_overwrite(&mut h, "y");
            assert_eq!(fs::read(&file).expect("kept"), b"new");
            assert!(h.buffer("Messages").contains("Cannot write"), "{}", h.screen());
            assert_eq!(fs::read_dir(&out).expect("directory").count(), 1);
        }
    }

    #[test]
    fn a_failed_symlink_keeps_the_old_file() {
        let dir = TestDir::new("link-failed");
        let out = dir.path("out");
        fs::create_dir_all(&out).expect("destination");
        let to = out.join("old");
        fs::write(&to, "keep").expect("original");
        let mut h = Harness::new(HarnessOpts::default()).expect("harness");
        let result = finish(&mut h, move |core| async move {
            let link = ned_dir::archive::index::Member {
                kind: ned_platform::fs::FileType::Symlink,
                link: Some("bad\0target".into()),
                path: "old".into(),
                ..Default::default()
            };
            let dest = ned_platform::fs::transfer::Destination::inspect(&*core.services().vfs, to.clone())
                .await
                .expect("old file");
            member::extract(
                &core,
                (Path::new("links.tar"), Format::Tar),
                (member::Directory::Chosen(&out), &Default::default()),
                vec![member::Extract {
                    member: link,
                    to: to.clone(),
                }],
                &member::Approved::from_iter([(to, dest)]),
                &CancelToken::detached(),
            )
            .await
            .is_err()
        });
        assert_eq!(result, Some(true));
        assert_eq!(fs::read_to_string(dir.path("out/old")).expect("old file"), "keep");
    }

    #[test]
    fn bsdtar_extracts_a_hard_link_when_only_one_of_the_pair_needs_overwrite() {
        if !has_bsdtar() {
            return;
        }
        for existing in [&["a", "c"][..], &["b"]] {
            let dir = TestDir::new("mixed-link");
            let path = dir.path("mixed.tar");
            tar_of(&path, &[("a", b"first"), ("b", b"payload")], &[("c", "b")]);
            let out = dir.path("out");
            fs::create_dir(&out).expect("destination");
            for name in existing {
                fs::write(out.join(name), "old").expect("conflict");
            }
            let mut h = with_processes();
            assert!(visit(&mut h, &path, Format::Program));
            h.keys("m m m M-x archive.extract RET")
                .type_text("out")
                .keys("RET")
                .settle();
            assert!(asks_to_overwrite(&h.screen()), "{}", h.screen());
            answer_overwrite(&mut h, "y");
            assert!(
                h.buffer("Messages").contains("Extracted 3 members"),
                "{}",
                h.buffer("Messages")
            );
            assert_eq!(fs::read(out.join("a")).expect("first"), b"first");
            for name in ["b", "c"] {
                assert_eq!(fs::read(out.join(name)).expect("pair"), b"payload");
            }
        }
    }

    enum Entry<'a> {
        Dir,
        File(&'a [u8]),
        Symlink(&'a Path),
        HardLink(&'a str),
    }

    fn tar_with_links(path: &Path, entries: &[(&str, Entry<'_>)]) {
        let mut b = tar::Builder::new(Vec::new());
        for (name, entry) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(0);
            h.set_mode(0o755);
            h.set_mtime(1_700_000_000);
            let added = match entry {
                Entry::Dir => {
                    h.set_mode(0o700);
                    h.set_entry_type(tar::EntryType::Directory);
                    b.append_data(&mut h, name, std::io::empty())
                }
                Entry::File(data) => {
                    h.set_size(data.len() as u64);
                    b.append_data(&mut h, name, *data)
                }
                Entry::Symlink(target) => {
                    h.set_entry_type(tar::EntryType::Symlink);
                    b.append_link(&mut h, name, target)
                }
                Entry::HardLink(target) => {
                    h.set_entry_type(tar::EntryType::Link);
                    b.append_link(&mut h, name, target)
                }
            };
            added.expect("a member");
        }
        fs::write(path, b.into_inner().expect("the tar")).expect("the archive");
    }

    #[test]
    fn extracting_a_private_directory_preserves_its_mode() {
        if !ned_platform::test_tools::unix_only("Unix permissions") {
            return;
        }
        let dir = TestDir::new("extract-private");
        let archive = dir.path("private.tar");
        tar_with_links(&archive, &[("private", Entry::Dir)]);
        let out = dir.path("out");
        let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
        assert_eq!(
            extract(&mut h, (&archive, Format::Tar), &out, &["private"], &[]),
            Some(Ok(1))
        );
        assert_eq!(
            ned_platform::test_tools::mode(&out.join("private")).expect("mode"),
            Some(0o700)
        );
    }

    /// Treat case variants and both Unicode spellings of é as the same name below `root`.
    struct Folding {
        inner: Arc<dyn Vfs>,
        root: PathBuf,
    }

    impl Folding {
        fn below(root: &Path, services: ServiceOverrides) -> ServiceOverrides {
            let root = root.to_path_buf();
            ServiceOverrides {
                vfs: Some(Arc::new(move |inner| {
                    Arc::new(Folding {
                        inner,
                        root: root.clone(),
                    })
                })),
                ..services
            }
        }

        fn at(&self, path: &Path) -> PathBuf {
            path.strip_prefix(&self.root)
                .map(|rest| rest.to_str().expect("UTF-8").to_lowercase())
                .map_or_else(
                    |_| path.to_path_buf(),
                    |rest| self.root.join(rest.replace("e\u{301}", "\u{e9}")),
                )
        }
    }

    impl Vfs for Folding {
        fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.inner.read(&self.at(p))
        }
        fn open_reader(&self, p: &Path) -> BoxFuture<'_, io::Result<Box<dyn SeekRead>>> {
            self.inner.open_reader(&self.at(p))
        }
        fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.inner.stat(&self.at(p))
        }
        fn lstat_many_checked(
            &self,
            paths: Vec<PathBuf>,
        ) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
            self.inner
                .lstat_many_checked(paths.iter().map(|p| self.at(p)).collect())
        }
        fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.inner.list_dir(&self.at(p))
        }
        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.inner.save(&self.at(p), data, request)
        }
        fn write_exclusive_buffered(
            &self,
            p: &Path,
            data: Bytes,
            mode: u32,
        ) -> BoxFuture<'_, io::Result<()>> {
            self.inner.write_exclusive_buffered(&self.at(p), data, mode)
        }
        fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.inner.create_dir_all(&self.at(p))
        }
        fn symlink(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.inner.symlink(target, &self.at(link))
        }
    }

    fn makes_symlinks(dir: &TestDir) -> bool {
        ned_platform::test_tools::symlink_or_skip("nothing", dir.path("probe"))
    }

    /// Case folding or Unicode normalization can make a directory and a symlink share one name.
    #[test]
    fn no_member_is_written_through_a_link_of_the_same_archive() {
        for (format, folding) in [
            (Format::Tar, false),
            (Format::Tar, true),
            // `bsdtar` writes by itself, to the real file system.
            (Format::Program, false),
        ] {
            if format == Format::Program && !has_bsdtar() {
                continue;
            }
            for (real, link) in [("out", "Out"), ("caf\u{e9}", "cafe\u{301}")] {
                for link_first in [false, true] {
                    let case = format!("{format:?}, folding {folding}, {link}, link first {link_first}");
                    let dir = TestDir::new("link-twin");
                    if !makes_symlinks(&dir) {
                        return;
                    }
                    let outside = dir.path("outside");
                    fs::create_dir(&outside).expect("a directory next to the target");
                    let real_dir = format!("pkg/{real}");
                    let (file, copy) = (format!("{real_dir}/deep/x.txt"), format!("{real_dir}/copy.txt"));
                    let link = format!("pkg/{link}");
                    let mut entries = vec![
                        (real_dir.as_str(), Entry::Dir),
                        (link.as_str(), Entry::Symlink(&outside)),
                        (file.as_str(), Entry::File(b"deep")),
                        ("other.txt", Entry::File(b"other")),
                        // Its target is not extracted with it, so ned writes this one for `bsdtar` too.
                        (copy.as_str(), Entry::HardLink("other.txt")),
                    ];
                    if link_first {
                        entries.swap(0, 1);
                    }
                    let archive = dir.path("twin.tar");
                    tar_with_links(&archive, &entries);
                    let out = dir.path("target");
                    let mut services = ned_app::headless::ext::proc::services();
                    if folding {
                        services = Folding::below(&out, services);
                    }
                    let mut h = Harness::new(HarnessOpts {
                        services,
                        ..HarnessOpts::default()
                    })
                    .expect("a harness");
                    assert!(visit(&mut h, &archive, format), "{case}");
                    let text = h.buffer("twin.tar/");
                    point_at(&mut h, name_at(&text, "pkg"));
                    h.keys("M-x archive.extract RET").type_text("target").keys("RET");
                    h.wait_for(
                        |h| {
                            let log = h.buffer("Messages");
                            log.contains("Extracted") || log.contains("Cannot")
                        },
                        Duration::from_secs(20),
                    )
                    .expect("the extraction ended");
                    let left: Vec<_> = fs::read_dir(&outside).expect("listed").flatten().collect();
                    assert!(left.is_empty(), "{case}: {left:?}\n{}", h.buffer("Messages"));
                    if folding {
                        let log = h.buffer("Messages");
                        assert!(log.contains("Cannot write"), "{case}: {log}");
                        let read = |name: &str| fs::read_to_string(out.join(name)).ok();
                        assert_eq!(read(&file).as_deref(), Some("deep"), "{case}");
                        assert_eq!(read(&copy).as_deref(), Some("other"), "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn links_are_made_after_the_files_deepest_first() {
        let dir = TestDir::new("link-order");
        if !makes_symlinks(&dir) {
            return;
        }
        let outside = dir.path("outside");
        fs::create_dir(&outside).expect("a directory next to the target");
        let archive = dir.path("order.tar");
        tar_with_links(
            &archive,
            &[
                ("Top", Entry::Symlink(&outside)),
                ("top", Entry::Dir),
                ("top/inner", Entry::Symlink(Path::new("a.txt"))),
                ("top/a.txt", Entry::File(b"a")),
            ],
        );
        let out = dir.path("target");
        let mut h = Harness::new(HarnessOpts {
            services: Folding::below(&out, ServiceOverrides::default()),
            ..HarnessOpts::default()
        })
        .expect("a harness");
        let into = out.clone();
        let written = finish(&mut h, move |core| async move {
            let cancel = CancelToken::detached();
            let index = member::read_index(&core, &archive, Format::Tar, &cancel)
                .await
                .expect("the index");
            let items = ["Top", "top", "top/inner", "top/a.txt"]
                .map(|p| member::Extract {
                    member: index.get(p).expect("a member").clone(),
                    to: into.join(p),
                })
                .into();
            let none = member::Approved::default();
            member::extract(
                &core,
                (&archive, Format::Tar),
                (member::Directory::Chosen(&into), &index),
                items,
                &none,
                &cancel,
            )
            .await
            .map_err(|err| err.to_string())
        })
        .expect("the extraction ended");
        let err = written.expect_err("two members have one name there");
        assert!(err.starts_with("Cannot write") && err.contains("Top"), "{err}");
        assert_eq!(
            fs::read_to_string(out.join("top/a.txt")).ok().as_deref(),
            Some("a")
        );
        assert_eq!(
            fs::read_link(out.join("top/inner")).ok().as_deref(),
            Some(Path::new("a.txt")),
            "made before the link above its name was refused"
        );
        assert_eq!(fs::read_dir(&outside).expect("listed").count(), 0);
    }

    #[test]
    fn a_hard_link_copied_after_bsdtar_does_not_follow_a_link_it_made() {
        if !ned_platform::test_tools::unix_only(
            "Its fake bsdtar is a shell script, which Windows cannot run as a program.",
        ) {
            return;
        }
        let dir = TestDir::new("link-after-program");
        let outside = dir.path("outside");
        fs::create_dir(&outside).expect("a directory next to the target");
        // Simulate `bsdtar` extracting where `Out` and `out` name the same directory.
        let fake = dir.path("fake-bsdtar");
        fs::write(
            &fake,
            format!(
                "#!/bin/sh\n[ \"$1\" = -xOf ] && {{ printf other; exit; }}\nmkdir \"$4/pkg\" && ln -s '{}' \"$4/pkg/out\"\n",
                outside.display()
            ),
        )
        .expect("the fake");
        ned_platform::test_tools::set_mode(&fake, 0o755).expect("runnable");
        let mut h = with_processes();
        h.update(|cx| {
            cx.services()
                .env
                .set_program("bsdtar", Some(fake.into_os_string()));
        });
        let archive = dir.path("x.7z");
        let into = dir.path("target");
        let written = finish(&mut h, move |core| async move {
            let entry = |path: &str, at| ned_dir::archive::index::Member {
                path: path.to_owned(),
                raw: Some(path.to_owned()),
                ordinal: Some(at),
                ..Default::default()
            };
            let link = ned_dir::archive::index::Member {
                kind: ned_platform::fs::FileType::Symlink,
                link: Some("..".to_owned()),
                ..entry("pkg/Out", 0)
            };
            let copy = ned_dir::archive::index::Member {
                hard_link: Some("other.txt".to_owned()),
                ..entry("pkg/out/copy.txt", 2)
            };
            let index =
                ned_dir::archive::index::Index::new(vec![link.clone(), entry("other.txt", 1), copy.clone()]);
            let items = [link, copy]
                .map(|member| member::Extract {
                    to: into.join(&member.path),
                    member,
                })
                .into();
            member::extract(
                &core,
                (&archive, Format::Program),
                (member::Directory::Chosen(&into), &index),
                items,
                &member::Approved::default(),
                &CancelToken::detached(),
            )
            .await
            .map_err(|err| err.to_string())
        })
        .expect("the extraction ended");
        let left: Vec<_> = fs::read_dir(&outside).expect("listed").flatten().collect();
        assert!(left.is_empty(), "{left:?}");
        let err = written.expect_err("the directory is a link now");
        assert!(err.starts_with("Cannot write"), "{err}");
    }

    fn with_processes() -> Harness {
        Harness::new(HarnessOpts {
            services: ned_app::headless::ext::proc::services(),
            ..HarnessOpts::default()
        })
        .expect("a harness")
    }

    fn has_bsdtar() -> bool {
        std::process::Command::new("bsdtar")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    #[test]
    fn bsdtar_extracts_stars_question_marks_and_backslashes_literally() {
        if !ned_platform::test_tools::unix_only("These file names are illegal on Windows.") || !has_bsdtar() {
            return;
        }
        let dir = TestDir::new("patterns");
        let archive = dir.path("names.tar");
        let names = ["f*", "f?", r"f\x"];
        tar_of(
            &archive,
            &[
                ("f*", b"star"),
                ("f?", b"question"),
                (r"f\x", b"slash"),
                ("fx", b"other"),
            ],
            &[],
        );
        let mut h = with_processes();
        assert!(visit(&mut h, &archive, Format::Program));
        let listing = h.buffer("names.tar/");
        for name in names {
            assert!(listing.contains(&format!(" {name}\n")), "{listing}");
        }
        open(&mut h, "names.tar/", r"f\x");
        h.wait_for(|h| has_buffer(h, r"f\x (names.tar)"), Duration::from_secs(10))
            .expect("the member opens");
        assert_eq!(h.buffer(r"f\x (names.tar)"), "slash");
        let out = dir.path("out");
        assert_eq!(
            extract(&mut h, (&archive, Format::Program), &out, &names, &[]),
            Some(Ok(3))
        );
        for (name, expected) in names.into_iter().zip(["star", "question", "slash"]) {
            assert_eq!(fs::read_to_string(out.join(name)).expect("extracted"), expected);
        }
        assert!(!out.join("fx").exists());
    }

    #[test]
    fn bsdtar_separates_link_annotations_from_both_operands() {
        if !has_bsdtar() {
            return;
        }
        let dir = TestDir::new("link-boundary");
        let archive = dir.path("notes.tar");
        tar_of(
            &archive,
            &[
                ("report", b"original"),
                ("base", b"base"),
                ("copy link to base", b"other"),
            ],
            &[("report link to copy", "base"), ("twin", "copy link to base")],
        );
        let mut h = with_processes();
        assert!(visit(&mut h, &archive, Format::Program));
        let listing = h.buffer("notes.tar/");
        assert!(listing.contains(" report link to copy\n"), "{listing}");
        let out = dir.path("out");
        for (name, data) in [
            ("report", "original"),
            ("report link to copy", "base"),
            ("twin", "other"),
        ] {
            assert_eq!(
                extract(&mut h, (&archive, Format::Program), &out, &[name], &[]),
                Some(Ok(1))
            );
            assert_eq!(fs::read_to_string(out.join(name)).expect("extracted"), data);
        }
    }

    #[test]
    fn bsdtar_lists_in_an_english_locale() {
        if !ned_platform::test_tools::unix_only(
            "Its fake bsdtar is a shell script, which Windows cannot run as a program.",
        ) {
            return;
        }
        let dir = TestDir::new("locale");
        let fake = dir.path("fake-bsdtar");
        fs::write(
            &fake,
            "#!/bin/sh\nprintf -- '-rw-r--r--  0 me me 3 Nov 18 10:00 %s.txt\\n' \"$LC_ALL\"\n",
        )
        .expect("the fake");
        ned_platform::test_tools::set_mode(&fake, 0o755).expect("runnable");
        let archive = dir.path("x.7z");
        fs::write(&archive, b"7z").expect("an archive");
        let mut h = with_processes();
        let program = fake.clone();
        h.update(|cx| {
            cx.services()
                .env
                .set_program("bsdtar", Some(program.into_os_string()));
        });
        let path = archive.clone();
        let names = finish(&mut h, move |core| async move {
            let index = member::read_index(&core, &path, Format::Program, &CancelToken::detached())
                .await
                .map_err(|err| ned_core::CmdError::from(err).to_string())?;
            Ok::<_, String>(index.members.iter().map(|m| m.path.clone()).collect::<Vec<_>>())
        });
        assert_eq!(
            names,
            Some(Ok(vec!["C.UTF-8.txt".to_owned()])),
            "dir.archive_program runs with LC_ALL=C.UTF-8"
        );
    }
}
