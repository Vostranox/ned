// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the tests make their fixtures on their own thread, not on the core"
)]

mod dirvish {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use futures_util::future::BoxFuture;
    use ned_app::headless::{Harness, HarnessOpts};
    use ned_base::{BufferId, Pos};
    use ned_complete::preview::{self, FOLLOW_DELAY, Kind, Made, Provider, Request};
    use ned_core::option::store::{self, SetRequest};
    use ned_core::option::{OptScope, Source};
    use ned_core::registry::{OwnerClass, Registrar};
    use ned_core::value::Value;
    use ned_core::view::ops;
    use ned_dir::browse::collapse::{DIR_FACE, EMPTY_FACE};
    use ned_dir::buffer::REUSE_BUFFER;
    use ned_platform::fs::{Bytes, DirChildren, DirEntry, SaveRequest, SavedFile, Stat, Vfs};
    use ned_text::{DecorFilter, DecorKind, DecorLayer};
    use tokio::sync::Notify;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> TestDir {
            let path = std::env::temp_dir().join(format!("ned-dirvish-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("a directory");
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

        fn dir(&self, rel: &str) -> PathBuf {
            let path = self.path(rel);
            fs::create_dir_all(&path).expect("a directory");
            path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn listing(dir: &Path) -> (Harness, BufferId) {
        listing_with(dir, HarnessOpts::default())
    }

    fn listing_with(dir: &Path, opts: HarnessOpts) -> (Harness, BufferId) {
        let mut h = Harness::new(opts).expect("a harness");
        h.update(|cx| {
            for name in [REUSE_BUFFER.name, "dir.collapse"] {
                let option = cx.editor().reg.options.id(name).expect("the option");
                let request = SetRequest {
                    option,
                    scope: OptScope::Global,
                    value: Some(Value::Bool(true)),
                    source: Source::Session,
                };
                store::set_now(cx, request).expect("a boolean");
            }
        });
        let buf = h
            .update(|cx| ned_dir::buffer::open_dir(cx, dir))
            .expect("a listing");
        h.settle();
        (h, buf)
    }

    fn windows(h: &Harness) -> Vec<String> {
        h.core()
            .read(|r| {
                let ed = r.editor();
                let (_, frame) = ed.frames.iter().next().expect("a frame");
                let tab = frame.tab().expect("a tab");
                tab.root
                    .views()
                    .into_iter()
                    .filter_map(|v| ed.views.get(v).and_then(|v| ed.buffers.get(v.buffer)))
                    .map(|b| b.name().to_string())
                    .collect()
            })
            .expect("the core is free")
    }

    fn preview(h: &Harness) -> (String, String) {
        let name = windows(h).pop().expect("a window");
        let text = h.buffer(&name);
        (name, text)
    }

    fn goto(h: &mut Harness, buf: BufferId, name: &str) {
        let at = position(h, buf, &format!(" {name}\n"));
        h.update(|cx| {
            let ed = cx.editor();
            let view = ops::selected(ed, ed.frames.iter().next().expect("a frame").0).expect("a window");
            ed.views.get_mut(view).expect("its view").sels = ned_text::SelectionSet::new(at + 1);
        });
        h.settle();
    }

    fn position(h: &Harness, buf: BufferId, needle: &str) -> Pos {
        h.core()
            .read(|r| {
                let b = r.editor().buffers.get(buf).expect("the listing");
                let text = b.text().slice(0..b.text().len()).to_string();
                text.find(needle)
                    .unwrap_or_else(|| panic!("no `{needle}` in\n{text}"))
            })
            .expect("the core is free")
    }

    struct Stuck(Arc<AtomicBool>);

    impl Provider for Stuck {
        fn make(&self, req: Request) -> BoxFuture<'static, Made> {
            let cancelled = Arc::clone(&self.0);
            Box::pin(async move {
                while !req.cancel.is_cancelled() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                cancelled.store(true, Ordering::SeqCst);
                Made::Message(String::new())
            })
        }
    }

    #[test]
    fn a_read_no_pane_waits_for_is_cancelled() {
        let dir = TestDir::new("cancel");
        let slow = dir.file("a.mp4", "");
        dir.file("b.txt", "beta\n");
        let (mut h, buf) = listing(&dir.0);
        let cancelled = Arc::new(AtomicBool::new(false));
        let stuck = Arc::new(Stuck(Arc::clone(&cancelled)));
        h.update(move |cx| {
            let unit = cx.editor().units.open("a slow provider");
            let mut reg = Registrar::new(cx.editor(), unit, OwnerClass::Base);
            preview::register(&mut reg, Kind::Video, stuck);
        });
        goto(&mut h, buf, "a.mp4");
        h.keys("r");
        h.advance(FOLLOW_DELAY);
        let reading = h.update(|cx| preview::reading(cx.editor()));
        assert!(reading.contains(&slow), "the video is being read: {reading:?}");
        h.keys("n").settle();
        let reading = h.update(|cx| preview::reading(cx.editor()));
        assert!(!reading.contains(&slow), "its read stopped: {reading:?}");
        h.wait_for(|_| cancelled.load(Ordering::SeqCst), Duration::from_secs(10))
            .expect("the provider saw its read cancelled");
        assert_eq!(preview(&h), ("preview: b.txt".to_owned(), "beta\n".to_owned()));
    }

    fn decorations(h: &mut Harness, buf: BufferId, name: &str) -> Vec<String> {
        let at = position(h, buf, &format!(" {name}\n"));
        h.update(|cx| {
            let ed = cx.editor();
            let faces = [DIR_FACE, EMPTY_FACE].map(|f| (ed.reg.faces.id(f), f));
            let ns = ned_core::decor::namespace(ed, "dirvish-collapse");
            let b = ed.buffers.get(buf).expect("the listing");
            let filter = DecorFilter {
                view: None,
                layer: DecorLayer::All,
                namespaces: Some(vec![ns]),
            };
            b.decor()
                .query(at..at + name.len() + 2, &filter)
                .map(|(_, _, d)| match &d.kind {
                    DecorKind::Inline { text, .. } => text.text.to_string(),
                    DecorKind::Highlight { face } => faces
                        .iter()
                        .find(|(id, _)| *id == Some(*face))
                        .map_or("?", |(_, name)| name)
                        .to_owned(),
                    other => format!("{other:?}"),
                })
                .collect()
        })
    }

    #[derive(Default)]
    struct ProbeGate {
        entered: AtomicBool,
        reads: AtomicUsize,
        release: Notify,
    }

    /// Hold the first `dir_children` result for `new` until the gate opens.
    struct HeldProbe(Arc<dyn Vfs>, Arc<ProbeGate>);

    impl Vfs for HeldProbe {
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.0.read(path)
        }

        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.0.stat(path)
        }

        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            if path == Path::new("/ssh:example:/") {
                return Box::pin(std::future::ready(Ok(Vec::new())));
            }
            self.0.list_dir(path)
        }

        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.0.save(p, data, request)
        }

        fn dir_children(&self, path: &Path) -> BoxFuture<'_, io::Result<DirChildren>> {
            self.1.reads.fetch_add(1, Ordering::SeqCst);
            let children = self.0.dir_children(path);
            if !path.ends_with("new") {
                return children;
            }
            Box::pin(async move {
                let result = children.await;
                if !self.1.entered.swap(true, Ordering::SeqCst) {
                    self.1.release.notified().await;
                }
                result
            })
        }
    }

    #[test]
    fn a_branch_added_during_a_probe_shortens_the_chain() {
        use ned_platform::watch::{ChangeKind, FsBatch, FsChange};

        let dir = TestDir::new("branch");
        dir.dir("entry/b/new");
        let gate = Arc::new(ProbeGate::default());
        gate.release.notify_one();
        let held = gate.clone();
        let mut opts = HarnessOpts::default();
        opts.services.vfs = Some(Arc::new(move |inner| Arc::new(HeldProbe(inner, held.clone()))));
        let (mut h, buf) = listing_with(&dir.0, opts);
        assert_eq!(decorations(&mut h, buf, "entry"), ["|b|new"]);

        gate.entered.store(false, Ordering::SeqCst);
        h.keys("g");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("the refresh has read b");
        h.core().services().watch.inject(FsBatch {
            changes: vec![FsChange {
                path: dir.file("entry/b/second", ""),
                kind: ChangeKind::Created,
            }],
            rescan: false,
        });
        h.advance(Duration::ZERO);
        assert!(
            decorations(&mut h, buf, "entry").is_empty(),
            "the old chain is invalid"
        );
        gate.release.notify_one();
        h.settle();
        assert_eq!(decorations(&mut h, buf, "entry"), ["|b"]);

        let reads = gate.reads.load(Ordering::SeqCst);
        h.core().services().watch.inject(FsBatch {
            changes: vec![FsChange {
                path: dir.path("entry/b/second"),
                kind: ChangeKind::Modified,
            }],
            rescan: false,
        });
        h.settle();
        assert_eq!(
            gate.reads.load(Ordering::SeqCst),
            reads,
            "a write keeps the chain"
        );
        h.keys("f").settle();
        assert!(name_of(&h, buf).ends_with("/entry/b/"));
    }

    #[test]
    fn a_replacement_directory_cannot_visit_the_old_chain_while_probing() {
        let dir = TestDir::new("replacement");
        dir.dir("entry/old");
        let gate = Arc::new(ProbeGate::default());
        let held = gate.clone();
        let mut opts = HarnessOpts::default();
        opts.services.vfs = Some(Arc::new(move |inner| Arc::new(HeldProbe(inner, held.clone()))));
        let (mut h, buf) = listing_with(&dir.0, opts);
        assert_eq!(decorations(&mut h, buf, "entry"), ["|old"]);
        fs::remove_dir_all(dir.path("entry")).expect("remove old directory");
        let file = dir.file("entry", "replacement");
        h.keys("g").settle();
        assert!(decorations(&mut h, buf, "entry").is_empty());
        fs::remove_file(file).expect("remove file");
        dir.dir("entry/new");
        h.record_screens().keys("g");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(5))
            .expect("probing the new chain");
        h.advance(Duration::from_millis(250));
        assert!(decorations(&mut h, buf, "entry").is_empty(), "no stale chain");
        h.keys("f");
        gate.release.notify_one();
        h.settle();
        for screen in h.screens() {
            assert!(!screen.contains("entry|old"), "{screen}");
        }
        assert!(
            name_of(&h, buf).ends_with("/entry/"),
            "visit the directory itself"
        );
        assert!(h.screen().contains(" new\n"), "{}", h.screen());
    }

    fn name_of(h: &Harness, buf: BufferId) -> String {
        h.core()
            .read(|r| r.editor().buffers.get(buf).map(|b| b.name().to_string()))
            .expect("the core is free")
            .expect("the buffer")
    }

    fn buffers_named(h: &Harness, prefix: &str) -> usize {
        h.core()
            .read(|r| {
                r.editor()
                    .buffers
                    .iter()
                    .filter(|(_, b)| b.name().starts_with(prefix))
                    .count()
            })
            .expect("the core is free")
    }

    #[test]
    fn a_full_cache_keeps_its_previews_and_the_shown_ones_only() {
        let dir = TestDir::new("evict");
        let names: Vec<String> = (0..preview::CACHED + 4).map(|i| format!("f{i:02}.rs")).collect();
        // Keep the parent pane's name independent of TMPDIR, which can also start with "f".
        for name in &names {
            dir.file(&format!("files/{name}"), "fn main() {}\n");
        }
        let (mut h, buf) = listing(&dir.path("files"));
        goto(&mut h, buf, &names[0]);
        h.keys("r").settle();
        for name in &names[1..] {
            h.keys("n").settle();
            assert_eq!(preview(&h).0, format!("preview: {name}"));
        }
        // The parent pane's preview of the directory above keeps one of the places.
        assert_eq!(
            buffers_named(&h, "preview: f"),
            preview::CACHED - 1,
            "the previews shown least recently went"
        );
    }

    #[test]
    fn a_pipe_named_like_an_image_is_not_read() {
        if !ned_platform::test_tools::unix_only("A FIFO: Windows has no named pipes in the file system.") {
            return;
        }
        let dir = TestDir::new("fifo");
        let fifo = dir.path("pipe.png");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("skipped: mkfifo failed");
            return;
        }
        let (mut h, buf) = listing(&dir.0);
        goto(&mut h, buf, "pipe.png");
        // Open the write end to unblock a stuck FIFO reader.
        let (done, wait) = std::sync::mpsc::channel();
        let opener = std::thread::spawn(move || {
            if wait.recv_timeout(Duration::from_secs(4)).is_err() {
                let _ = ned_platform::test_tools::open_write_nonblocking(&fifo);
            }
        });
        let started = Instant::now();
        h.keys("r").settle();
        let took = started.elapsed();
        let _ = done.send(());
        assert_eq!(preview(&h).1, "Not a regular file (a named pipe)");
        opener.join().expect("the opener");
        assert!(
            took < Duration::from_secs(3),
            "the pipe held a file worker for {took:?}"
        );
    }

    /// Read permissions cannot rule out devices, especially when running as root.
    #[test]
    fn special_files_list_at_once_and_preview_without_a_read() {
        if !ned_platform::test_tools::unix_only("pipes, sockets and /dev: Unix only") {
            return;
        }
        let dir = TestDir::new("special");
        let made = std::process::Command::new("mkfifo")
            .arg(dir.path("pipe"))
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("skipped: mkfifo failed");
            return;
        }
        ned_platform::test_tools::socket_file(&dir.path("sock")).expect("a socket file");
        for (name, target) in [
            ("null", "/dev/null"),
            ("zero", "/dev/zero"),
            ("fd", "/proc/self/fd"),
        ] {
            ned_platform::test_tools::symlink(target, dir.path(name)).expect("a link");
        }
        let started = Instant::now();
        let (mut h, buf) = listing(&dir.0);
        let listed = started.elapsed();
        for name in [
            "pipe",
            "sock",
            "null -> /dev/null",
            "zero -> /dev/zero",
            "fd -> /proc/self/fd",
        ] {
            position(&h, buf, &format!(" {name}\n"));
        }
        assert!(listed < Duration::from_secs(3), "the listing took {listed:?}");
        goto(&mut h, buf, "pipe");
        h.keys("r").settle();
        for (name, says) in [
            ("pipe", "Not a regular file (a named pipe)"),
            ("sock", "Not a regular file (a socket)"),
            ("null -> /dev/null", "Not a regular file (a character device)"),
            ("zero -> /dev/zero", "Not a regular file (a character device)"),
        ] {
            goto(&mut h, buf, name);
            h.wait_for(|h| preview(h).1 == says, Duration::from_secs(3))
                .unwrap_or_else(|_| panic!("{name}: {:?}", preview(&h)));
        }
    }

    #[test]
    fn a_remote_root_has_no_local_parent_pane() {
        let mut opts = HarnessOpts::default();
        opts.services.vfs = Some(Arc::new(|inner| Arc::new(HeldProbe(inner, Arc::default()))));
        let (mut h, _) = listing_with(Path::new("/ssh:example:/"), opts);
        h.keys("r").settle();
        assert_eq!(windows(&h).len(), 2, "{}", h.screen());
    }
}
