// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod folder_change {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use futures_util::future::BoxFuture;
    use ned_app::assemble::ServiceOverrides;
    use ned_app::headless::{ClockMode, Harness, HarnessOpts};
    use ned_lua::Vm;
    use ned_platform::fs::{Bytes, DirEntry, FileKind, SaveRequest, SavedFile, Stat, Vfs};

    const WAIT: Duration = Duration::from_secs(10);

    /// Advance the manual clock past the input gate.
    const SLOW: Duration = Duration::from_millis(400);

    #[derive(Default)]
    struct Held {
        link: tokio::sync::Notify,
        stat_gate: tokio::sync::Notify,
        pending_stat: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        stat_calls: std::sync::atomic::AtomicUsize,
    }

    struct HeldVfs {
        inner: Arc<dyn Vfs>,
        held: Arc<Held>,
    }

    impl Vfs for HeldVfs {
        fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.inner.read(p)
        }

        fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            if p.ends_with("held-prefix")
                && let Some(wait) = self
                    .held
                    .pending_stat
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
            {
                self.held.stat_gate.notify_one();
                return Box::pin(async move {
                    let _ = wait.await;
                    Err(io::ErrorKind::NotFound.into())
                });
            }
            if p.file_name().is_some_and(|n| n == "held-link") {
                return Box::pin(async {
                    self.held.link.notified().await;
                    Ok(Stat {
                        kind: FileKind::Dir,
                        ..Stat::default()
                    })
                });
            }
            self.inner.stat(p)
        }

        fn stat_many_checked(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
            if !paths.iter().any(|p| p.ends_with("unavailable.txt")) {
                return self.inner.stat_many_checked(paths);
            }
            Box::pin(async move {
                self.held
                    .stat_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.held.stat_gate.notified().await;
                Ok(paths
                    .iter()
                    .map(|path| {
                        Err(if path.ends_with("unavailable.txt") {
                            io::ErrorKind::PermissionDenied.into()
                        } else {
                            io::ErrorKind::NotFound.into()
                        })
                    })
                    .collect())
            })
        }

        fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
            self.inner.canonicalize(p)
        }

        fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            if p.ends_with("locked") {
                return Box::pin(async { Err(io::ErrorKind::PermissionDenied.into()) });
            }
            let listed = self.inner.list_dir(p);
            Box::pin(async move {
                let mut entries = listed.await?;
                if let Some(link) = entries.iter_mut().find(|e| e.name == "held-link") {
                    link.stat.kind = FileKind::Symlink;
                }
                Ok(entries)
            })
        }

        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.inner.save(p, data, request)
        }

        fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.inner.create_dir_all(p)
        }

        fn write_exclusive(&self, p: &Path, data: Bytes, mode: Option<u32>) -> BoxFuture<'_, io::Result<()>> {
            self.inner.write_exclusive(p, data, mode)
        }
    }

    fn harness(held: &Arc<Held>, files: &[&str]) -> Harness {
        let held = Arc::clone(held);
        let mut h = Harness::new(HarnessOpts {
            clock: ClockMode::Manual,
            cols: 100,
            rows: 30,
            files: files
                .iter()
                .map(|f| ((*f).to_owned(), "x\n".to_owned()))
                .collect(),
            services: ServiceOverrides {
                vfs: Some(Arc::new(move |inner| {
                    Arc::new(HeldVfs {
                        inner,
                        held: Arc::clone(&held),
                    }) as Arc<dyn Vfs>
                })),
                ..ServiceOverrides::default()
            },
            ..HarnessOpts::default()
        })
        .expect("the harness starts");
        eval(
            &mut h,
            r#"ned.command.define("test.ask", {
                 doc = "Ask for a file.",
                 run = function(cx) cx.buffer:insert("<" .. tostring(ned.prompt.file{prompt = "File: "}) .. ">") end,
               })
               ned.keymap.set("global", "<f5>", "test.ask")"#,
        );
        h
    }

    fn eval(h: &mut Harness, code: &str) {
        let source = code.to_owned();
        h.run("test.lua", move |core| async move {
            let vm = Vm::of(&core).expect("the editor has a VM");
            vm.eval(&core, "test.lua", &source)
        })
        .expect("the evaluation ran")
        .unwrap_or_else(|err| panic!("{code}: {err}"));
    }

    fn set_layout(h: &mut Harness, layout: &str) {
        eval(h, &format!("ned.opt.prompt.layout = {layout:?}"));
    }

    const LAYOUTS: [&str; 3] = ["inline", "list", "float"];

    /// These fixture names appear as separate words in each layout, beside the typed path.
    fn shows_candidate(screen: &str, name: &str) -> bool {
        screen.split_whitespace().any(|word| word == name)
    }

    #[test]
    fn quitting_a_partial_path_drops_the_pending_stat() {
        let held = Arc::new(Held::default());
        let (release, wait) = tokio::sync::oneshot::channel();
        *held.pending_stat.lock().unwrap_or_else(PoisonError::into_inner) = Some(wait);
        let mut h = harness(&held, &["held-prefix-long/file"]);
        h.keys("<f5>");
        h.run("test.cancel-partial", move |core| async move {
            let input = core
                .read(|r| {
                    r.editor()
                        .ext
                        .get::<ned_core::runtime::feed::InputFeed>()
                        .cloned()
                })
                .expect("core")
                .expect("input");
            input.text("held-prefix/").expect("directory");
            held.stat_gate.notified().await;
            input.keys("C-g").expect("quit");
        })
        .expect("sent quit during stat");
        h.wait_for(|_| release.is_closed(), WAIT).expect("stat cancelled");
    }

    fn directory_prompt(held: &Arc<Held>, files: &[&str]) -> Harness {
        let mut h = harness(held, files);
        eval(
            &mut h,
            r#"ned.command.define("test.ask_dir", {
                 doc = "Ask for a directory.",
                 run = function(cx)
                   local path = ned.prompt.dir{prompt = "Dir: ", must_exist = true}
                   cx.buffer:insert("<" .. tostring(path) .. ">")
                 end,
               })
               ned.keymap.set("global", "<f6>", "test.ask_dir")"#,
        );
        h
    }

    #[test]
    fn a_directory_submission_waits_for_an_exact_link_before_accepting_a_partial_match() {
        let held = Arc::new(Held::default());
        let mut h = directory_prompt(&held, &["held-link-extra/file", "held-link"]);
        h.keys("<f6>").type_text("held-link").keys("RET");
        assert!(h.buffer("scratch").is_empty());
        held.link.notify_one();
        h.wait_for(|h| h.buffer("scratch").contains("held-link/>"), WAIT)
            .expect("the exact directory");
    }

    #[test]
    fn quitting_a_directory_prompt_cannot_submit_the_picker_below_it() {
        let held = Arc::new(Held::default());
        let mut h = directory_prompt(&held, &["ready.txt", "held-link-extra/file", "held-link"]);
        h.keys("<f5>")
            .type_text("ready")
            .keys("<f6>")
            .type_text("held-link");
        assert_eq!(h.update(|cx| cx.editor().prompts.len()), 2);
        h.keys("RET").advance(SLOW).keys("C-g").settle();
        assert_eq!(h.update(|cx| cx.editor().prompts.len()), 1);
        assert!(h.buffer("scratch").is_empty());
        h.keys("RET");
        assert!(h.buffer("scratch").contains("ready.txt>"));
    }

    #[test]
    fn editing_a_checked_path_and_restoring_its_text_still_invalidates_the_check() {
        let held = Arc::new(Held::default());
        let mut h = directory_prompt(&held, &["held-link-extra/file"]);
        h.keys("<f6>").type_text("held-link").keys("M-RET").advance(SLOW);
        h.type_text("x").keys("<backspace>");
        held.link.notify_one();
        h.settle();
        assert_eq!(h.update(|cx| cx.editor().prompts.len()), 1);
        assert!(h.buffer("scratch").is_empty());
        h.keys("C-g");
    }

    #[test]
    fn recent_files_ignore_a_missing_result_that_arrives_after_the_first_save() {
        use ned_store::schema::recent::RecentFiles;
        let held = Arc::new(Held::default());
        let mut h = harness(&held, &["unavailable.txt"]);
        eval(&mut h, "ned.opt.recent_files.exclude = {}");
        h.keys("C-x C-f unavailable.txt RET").settle();
        h.keys("C-x C-f new.txt RET").settle();
        h.keys("M-x file.recent RET");
        assert_eq!(held.stat_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        h.keys("C-g");
        h.type_text("new\n");
        h.keys("C-x C-s");
        assert_eq!(h.fixture().read("new.txt").as_deref(), Some("new\n"));

        held.stat_gate.notify_one();
        h.settle();
        let path = h.path("new.txt");
        assert!(h.update(|cx| {
            let journal = cx.services().store.journal::<RecentFiles>();
            journal.read(|files| files.visit_number(&path).is_some())
        }));
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a second writer replaces the test journal"
    )]
    fn a_late_missing_result_preserves_a_revisited_file_after_journal_replacement() {
        use ned_store::schema::recent::{RecentFiles, RecentRecord};
        use ned_store::{Journal, JournalState, StoreConfig, StoreService};
        let held = Arc::new(Held::default());
        let state = Arc::new(std::sync::OnceLock::new());
        let dir = Arc::clone(&state);
        let gate = Arc::clone(&held);
        let mut h = Harness::new(HarnessOpts {
            clock: ClockMode::Manual,
            services: ServiceOverrides {
                store: Some(Arc::new(move |ctx| {
                    let root = ctx.dirs.state().to_path_buf();
                    dir.set(root.clone()).expect("one service");
                    StoreService::open(StoreConfig {
                        dir: root,
                        cpu: ctx.cpu.clone(),
                        clock: Arc::clone(ctx.clock),
                        rt: ctx.rt.clone(),
                    })
                })),
                vfs: Some(Arc::new(move |inner| {
                    Arc::new(HeldVfs {
                        inner,
                        held: Arc::clone(&gate),
                    })
                })),
                ..ServiceOverrides::default()
            },
            ..HarnessOpts::default()
        })
        .expect("harness");
        set_layout(&mut h, "list");
        let file = state.get().expect("state directory").join(RecentFiles::FILE);
        let path = h.path("revisited.txt");
        let now = std::time::SystemTime::now();
        let recent = h.update(|cx| cx.services().store.journal::<RecentFiles>());
        h.run("load", |core| async move {
            core.services().store.load_all().await;
        });
        recent.append(RecentRecord::visit(&path, now));
        recent.append(RecentRecord::visit(&h.path("unavailable.txt"), now));
        h.run("flush", |core| async move {
            core.services().store.flush(WAIT).await;
        });
        h.keys("M-x file.recent RET").record_screens();
        assert!(h.screen().contains("revisited.txt"));
        assert_eq!(held.stat_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let later = now + Duration::from_secs(1);
        Journal::<RecentRecord>::open(file)
            .expect("other editor")
            .compact(|_| vec![RecentRecord::visit(&path, later)])
            .expect("replacement");
        h.advance(Duration::from_secs(2));
        recent.read(|_| {});
        h.wait_for(|_| recent.read(|files| files.len()) == 1, WAIT)
            .expect("replacement loaded");
        held.stat_gate.notify_one();
        h.settle();
        assert!(recent.read(|files| files.visit_number(&path).is_some()));
        for frame in h.screens() {
            assert!(frame.contains("revisited.txt"), "{frame}");
        }
        h.keys("C-g");
    }

    #[test]
    fn recent_files_show_before_validation_and_keep_unavailable_paths() {
        use ned_store::schema::recent::{RecentFiles, RecentRecord};
        let held = Arc::new(Held::default());
        let mut h = harness(&held, &[]);
        set_layout(&mut h, "list");
        let unavailable = h.path("unavailable.txt");
        let gone = h.path("gone.txt");
        let offline = h.path("unmounted/offline.txt");
        h.update(move |cx| {
            let journal = cx.services().store.journal::<RecentFiles>();
            for p in [unavailable, gone, offline] {
                journal.append(RecentRecord::visit(&p, std::time::SystemTime::now()));
            }
        });
        h.keys("M-x file.recent RET");
        let before = h.screen();
        assert!(
            before.contains("unavailable.txt") && before.contains("gone.txt"),
            "{before}"
        );
        held.stat_gate.notify_one();
        h.settle();
        let after = h.screen();
        assert!(
            after.contains("unavailable.txt") && after.contains("offline.txt") && !after.contains("gone.txt"),
            "{after}"
        );
        assert_eq!(held.stat_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        h.keys("C-g");
    }

    #[test]
    fn a_missing_file_under_an_existing_mount_point_returns_on_reconnect() {
        use ned_store::schema::recent::{RecentFiles, RecentRecord};
        let mut h = harness(&Arc::new(Held::default()), &["mount/local.txt", "other.txt"]);
        set_layout(&mut h, "list");
        let path = h.path("mount/report.txt");
        let recent = h.update(|cx| cx.services().store.journal::<RecentFiles>());
        let now = std::time::SystemTime::now();
        recent.append(RecentRecord::visit(&h.path("other.txt"), now));
        recent.append(RecentRecord::visit(&path, now));
        h.keys("M-x file.recent RET").settle();
        assert!(!h.screen().contains("report.txt"));
        assert!(recent.read(|files| files.visit_number(&path).is_some()));
        h.keys("C-g");
        h.fixture()
            .write("mount/report.txt", "back")
            .expect("file reappears");
        h.keys("M-x file.recent RET").settle();
        assert!(h.screen().contains("report.txt"));
        h.keys("C-g");
    }

    #[test]
    fn a_folder_that_fails_keeps_the_rows_and_says_why() {
        let held = Arc::new(Held::default());
        let mut h = harness(&held, &["alpha.txt", "beta.txt", "locked/inside.txt"]);
        for layout in LAYOUTS {
            set_layout(&mut h, layout);
            h.keys("<f5>");
            h.type_text("loc");
            let screen = h.screen();
            assert!(
                shows_candidate(&screen, "locked/") && !shows_candidate(&screen, "beta.txt"),
                "{layout}: the field filters the folder\n{screen}"
            );
            h.record_screens();
            h.type_text("ked/b");
            let screen = h.screen();
            assert!(
                screen.contains("error:") && shows_candidate(&screen, "locked/"),
                "{layout}: the rows stay and the prompt says why\n{screen}"
            );
            for frame in h.screens() {
                assert!(
                    !shows_candidate(&frame, "alpha.txt") && !shows_candidate(&frame, "beta.txt"),
                    "{layout}: a frame showed the old folder filtered by the new folder's field\n{frame}"
                );
            }
            eval(
                &mut h,
                r#"local ok, err = pcall(ned.picker.export)
                   assert(not ok and tostring(err):find("locked", 1, true), tostring(err))
                   assert(ned.picker.session(), "a failed export keeps the prompt open")"#,
            );
            h.keys("C-g");
        }
    }
}
