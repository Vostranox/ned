// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread writes the files the core reads, outside the core"
)]

mod files {
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime};

    use arc_swap::ArcSwap;
    use futures_util::future::{BoxFuture, LocalBoxFuture};
    use ned_base::{
        BufferId, CancelToken, CpuPool, InterruptState, ManualClock, PoolConfig, Prio, SubId, ViewId,
    };
    use ned_core::AsyncCx;
    use ned_core::buffer::{BufferFlags, BufferSpec};
    use ned_core::command::CmdError;
    use ned_core::edit::commit::{redo, undo};
    use ned_core::editor::{Editor, StartupInfo};
    use ned_core::event::bus::{Scope, Subscription};
    use ned_core::event::kinds::EventKind;
    use ned_core::files::conflict::{self, Resolution, resolve};
    use ned_core::files::encoding::{reopen_in, set_encoding};
    use ned_core::files::marks::{self, FileMark, ReadOnlyWhy};
    use ned_core::files::privileged::Privileged;
    use ned_core::files::recover;
    use ned_core::files::revert::{RevertOpts, revert};
    use ned_core::files::save::{
        self, Saved, save, save_as, save_some, save_turn, write_path, write_turn, write_turns,
    };
    use ned_core::files::sync::{self, Conflict};
    use ned_core::files::visit::{self, DirVisitor, Loaded};
    use ned_core::option::{OptScope, Source, store};
    use ned_core::prompt::Asker;
    use ned_core::registry::{OwnerClass, Registrar};
    use ned_core::runtime::{ServiceLane, Services, UiWaker, service_lane};
    use ned_core::value::{Callback, ScriptTask, Value};
    use ned_display::{ClipboardClient, MetricsTable, RouteEpoch, Snapshot, publish_channel};
    use ned_platform::dirs::Dirs;
    use ned_platform::fs::{Bytes, DirEntry, LocalVfs, SaveRequest, SavedFile, Stat, Vfs, save_copies};
    use ned_platform::proc::NullInspector;
    use ned_platform::watch::{ChangeKind, FsBatch, FsChange, WatchHub};
    use ned_proc::{EnvPolicy, Jobs};
    use ned_store::StoreService;
    use ned_text::{DecorFilter, DecorKind, Eol, Selection, SelectionSet, Text};
    use tokio::runtime::Runtime;
    use tokio::sync::Notify;
    use tokio::task::LocalSet;

    #[test]
    fn file_modes_follow_cookies_shebangs_and_msvc_headers() {
        let f = Fixture::new("modes");
        for (name, head, mode) in [
            ("string", "// -*- C++ -*-", "cpp"),
            ("other.c", "// -*- mode: c++-mode; coding: utf-8 -*-", "cpp"),
            ("array", "// -*- cxx -*-", "cpp"),
            ("run", "#!/usr/bin/python3\n# -*- sh -*-", "bash"),
            ("message", "# -*- Git commit message -*-", "gitcommit"),
            ("unknown.c", "// -*- unknown -*-", "c"),
            ("vector", "// vector standard header\r\n", "cpp"),
            ("xhash", "// xhash internal header\n", "cpp"),
            ("hash_map", "// hash_map extension header\n", "cpp"),
            ("notes.txt", "// vector standard header\n", "text"),
            ("README", "// example standard headers\n", "text"),
            ("build", "#!/bin/sh\n", "bash"),
            ("raw.c", "// -*- mode: fundamental -*-", "plain"),
        ] {
            f.assert_visit_mode(name, head, mode);
        }
    }

    #[test]
    fn a_stale_literal_picker_entry_never_creates_a_file_or_falls_back_to_its_base() {
        let f = Fixture::new("stale-literal");
        let base = f.write("main.cpp", b"one\ntwo");
        let literal = f.path("main.cpp:2");
        let view = f.window();
        let before = f.read(|ed| ed.views[view].buffer);
        let cancel = CancelToken::detached();
        let choose = || f.run(visit::find_at(&f.core, view, &literal, None, &cancel));
        let result = choose();
        assert!(result.is_err(), "stale choice opened as {result:?}");
        f.read(|ed| {
            assert_eq!(ed.views[view].buffer, before);
            assert!(ed.buffers.visiting(&literal).is_none());
            assert!(ed.buffers.visiting(&base).is_none());
        });
        if !ned_platform::RUNNING_ON_WINDOWS {
            f.write("main.cpp:2", b"literal");
            let live = f.noselect(&literal).expect("loaded");
            std::fs::remove_file(&literal).expect("deleted");
            assert_eq!(choose().expect("reuse the live buffer"), live);
            assert_eq!(f.read(|ed| ed.views[view].buffer), live);
            assert_eq!(f.text(live), "literal");
            assert!(!literal.exists());
            assert!(f.read(|ed| ed.buffers.visiting(&base).is_none()));
        }
    }

    #[test]
    fn named_visits_use_existing_files_and_keep_literal_names() {
        let f = Fixture::new("named-visit");
        f.write("x", "one\r\n二éz\r\nthree".as_bytes());
        let view = f.window();
        let named = |name: &str| {
            let (file, suffix) = name.split_once(':').expect("a location");
            let mut path = f.path(file);
            path.as_mut_os_string().push(format!(":{suffix}"));
            path
        };
        let visit = |name: &str| {
            let path = named(name);
            let b = f
                .run(visit::find_named(&f.core, view, &path, &CancelToken::detached()))
                .expect("visited");
            f.read(|ed| {
                let text = ed.buffers.get(b).expect("buffer");
                let sels = &ed.views[view].sels;
                (
                    text.name().to_string(),
                    sels.primary().head,
                    sels.primary().mark,
                    sels.region.is_active(),
                )
            })
        };
        assert_eq!(visit("x:2:3"), ("x".into(), 10, None, false));
        assert_eq!(visit("x:2-3"), ("x".into(), 5, Some(18), true));
        assert_eq!(visit("x:1"), ("x".into(), 0, None, false));
        if !ned_platform::RUNNING_ON_WINDOWS {
            std::fs::write(named("x:2"), b"literal").expect("literal name");
            assert_eq!(visit("x:2"), ("x:2".into(), 0, None, false));
            f.write("log:10", b"first\nsecond");
            assert_eq!(visit("log:10:2"), ("log:10".into(), 6, None, false));
        }
        // The target line begins after the first chunk of a streamed visit.
        let rows = visit::FIRST_PART as usize / 4;
        f.write("many", &b"abc\n".repeat(rows + 1));
        let last = rows + 1;
        assert_eq!(
            visit(&format!("many:{last}-{last}")),
            ("many".into(), rows * 4, Some(last * 4), true)
        );
        let before = f.read(|ed| ed.views[view].buffer);
        let cancelled = CancelToken::detached();
        cancelled.cancel();
        assert!(matches!(
            f.run(visit::find_named(&f.core, view, &named("x:1-2"), &cancelled)),
            Err(CmdError::Cancelled)
        ));
        assert_eq!(f.read(|ed| ed.views[view].buffer), before);
        let new = named("missing:12");
        assert!(
            f.run(visit::find_named(&f.core, view, &new, &CancelToken::detached()))
                .is_err()
        );
        let stale = f.path("removed");
        assert!(
            f.run(visit::find_at(
                &f.core,
                view,
                &stale,
                Some(ned_base::FileLocation::Point { line: 2, column: 1 }),
                &CancelToken::detached(),
            ))
            .is_err()
        );
        assert_eq!(f.read(|ed| ed.views[view].buffer), before);
        assert!(f.read(|ed| ed.buffers.visiting(&stale).is_none()));
        f.insert(before, 0, "after refused visit");
        f.save(before).expect("save the current buffer");
        assert!(!new.exists());
        assert!(!f.path("missing").exists());
    }

    const PATIENCE: Duration = Duration::from_secs(10);

    /// One worker, so the reads and writes of a test happen in the order it makes them.
    const IO_WORKERS: usize = 1;

    /// Gives `path` the same modification time each time, too old for a check to doubt a matching stat.
    fn set_long_ago(path: &Path) {
        let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        ned_platform::test_tools::set_modified(path, then).expect("set mtime");
    }

    struct Fixture {
        core: AsyncCx,
        rt: Runtime,
        local: LocalSet,
        _lane: ServiceLane,
        dir: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            Fixture::with_vfs(name, |vfs| vfs)
        }

        fn with_vfs(name: &str, wrap: impl FnOnce(Arc<dyn Vfs>) -> Arc<dyn Vfs>) -> Fixture {
            Fixture::with_services(name, |services, _| services.vfs = wrap(Arc::clone(&services.vfs)))
        }

        fn with_services(name: &str, change: impl FnOnce(&mut Services, &Path)) -> Fixture {
            // Nothing here has to survive a power loss, and a busy disk can hold a sync for seconds.
            ned_platform::fs::atomic::skip_syncs();
            let scratch = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
            let dir = scratch.join(format!("files-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("a scratch directory");
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            let (core_tx, lane) = service_lane();
            let (publisher, _subscriber) =
                publish_channel(Snapshot::default(), Arc::new(|| {}), Arc::new(|| {}));
            let cpu = CpuPool::new(PoolConfig {
                cpu_permits: 1,
                io_workers: IO_WORKERS,
            });
            let route = RouteEpoch::new();
            let mut services = Services {
                clock: Arc::new(ManualClock::new()),
                interrupt: Arc::new(InterruptState::default()),
                core: core_tx,
                ui: UiWaker::none(),
                rt: rt.handle().clone(),
                cpu: cpu.clone(),
                jobs: Jobs::null(),
                env: Arc::new(EnvPolicy::from_process()),
                store: StoreService::in_memory(),
                vfs: Arc::new(LocalVfs::new(cpu)),
                watch: WatchHub::inert(),
                inspector: Arc::new(NullInspector),
                clipboard: ClipboardClient::in_memory(),
                fonts: std::sync::Arc::new(ned_core::runtime::NoFonts),
                publisher,
                metrics: Arc::new(ArcSwap::from_pointee(MetricsTable::fixed(8, 20, 15))),
                route: route.clone(),
            };
            change(&mut services, &dir);
            let mut editor = Editor::new(route);
            let unit = editor.units.open("ned-core");
            ned_core::install(&mut Registrar::new(&mut editor, unit, OwnerClass::Base))
                .expect("the core registers");
            // Keep safety copies from in-place writes in the fixture's own state directory.
            editor
                .ext
                .insert(Dirs::under(&dir.join(".ned"), "ned-test-files").expect("directories"));
            // A target inside the checkout must not add a project settings read to a save.
            // Markers inside the fixture still apply.
            editor.projects.insert(scratch, None);
            editor.start(dir.clone(), (640, 480), 1.0);
            Fixture {
                core: AsyncCx::new(editor, services),
                rt,
                local: LocalSet::new(),
                _lane: lane,
                dir,
            }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.path(name);
            std::fs::write(&path, bytes).expect("the file is written");
            path
        }

        fn run<T>(&self, fut: impl Future<Output = T>) -> T {
            self.local.block_on(&self.rt, fut)
        }

        /// Block I/O now. Awaiting the result lets queued requests finish before the visit resumes.
        fn hold_io(&self) -> impl Future<Output = ()> + '_ {
            self.hold_worker(Prio::Io)
        }

        /// Block the lane now. Awaiting the future drains queued jobs before releasing the other workers.
        fn hold_worker(&self, prio: Prio) -> impl Future<Output = ()> + '_ {
            let cpu = &self.core.services().cpu;
            let workers = match prio {
                Prio::Interactive => cpu.budget().size() + 1,
                Prio::Background => cpu.budget().size(),
                Prio::Io => IO_WORKERS,
            };
            let mut held: Vec<_> = (0..workers)
                .map(|_| {
                    let (release, hold) = std::sync::mpsc::channel::<()>();
                    let busy = cpu.run(prio, CancelToken::never(), move |_| {
                        let _ = hold.recv();
                    });
                    (release, busy)
                })
                .collect();
            async move {
                // Only one worker is free from here, so it takes the queued jobs in order.
                let (release, busy) = held.remove(0);
                drop(release);
                busy.await.expect("worker released");
                cpu.run(prio, CancelToken::never(), |_| ())
                    .await
                    .expect("worker drained");
                for (release, busy) in held {
                    drop(release);
                    busy.await.expect("worker released");
                }
            }
        }

        /// Suspend a visit or save at its next I/O request, then let the worker answer it.
        async fn io_step(&self, mut task: std::pin::Pin<&mut impl Future>) {
            let release = self.hold_io();
            assert!(futures_util::poll!(&mut task).is_pending());
            release.await;
        }

        /// Advance a restore through the open buffer check, just before it plans the edit.
        async fn before_recovery_plan(&self, mut restoring: std::pin::Pin<&mut impl Future>) {
            self.io_step(restoring.as_mut()).await; // remember the draft's identity for cleanup
            self.io_step(restoring.as_mut()).await; // read the draft

            // Decoding and hashing run on a separate worker. Draining I/O cannot wait for them.
            let decoding = self.hold_worker(Prio::Interactive);
            assert!(futures_util::poll!(restoring.as_mut()).is_pending());
            decoding.await;

            self.io_step(restoring.as_mut()).await; // check the visited path
            self.io_step(restoring.as_mut()).await; // refresh the open buffer
        }

        /// Leave the conflict plan ready to apply, after the file read and comparison.
        async fn plan_resolution(&self, mut task: std::pin::Pin<&mut impl Future>) {
            self.io_step(task.as_mut()).await;
            self.io_step(task.as_mut()).await;
            for prio in [Prio::Background, Prio::Interactive] {
                let done = self.hold_worker(prio);
                assert!(futures_util::poll!(&mut task).is_pending());
                done.await;
            }
        }

        async fn wait_for_question(&self) {
            use ned_core::prompt::buffer;
            let asked = async {
                while self.read(|ed| buffer::innermost(ed, ed.focused_frame().expect("frame")).is_none()) {
                    tokio::task::yield_now().await;
                }
            };
            tokio::time::timeout(PATIENCE, asked).await.expect("the question");
        }

        fn answer_yes(&self) {
            self.answer(true);
        }

        fn answer(&self, yes: bool) {
            use ned_core::command::ArgValue;
            use ned_core::prompt::buffer;
            self.core
                .update(|cx| {
                    let ed = cx.editor();
                    let id = buffer::innermost(ed, ed.focused_frame().expect("frame")).expect("question");
                    buffer::accept(cx, id, ArgValue::Bool(yes));
                })
                .expect("free");
        }

        /// Stop after encoding, before the final stat and publication.
        async fn encode_save(&self, mut saving: std::pin::Pin<&mut impl Future>) {
            self.io_step(saving.as_mut()).await; // before the hooks
            self.io_step(saving.as_mut()).await; // write protection
            self.io_step(saving.as_mut()).await; // after the hooks
            let encode = self.hold_worker(Prio::Interactive);
            assert!(futures_util::poll!(&mut saving).is_pending());
            encode.await;
        }

        async fn before_final_stat(&self, mut saving: std::pin::Pin<&mut impl Future>) {
            self.encode_save(saving.as_mut()).await;
            self.io_step(saving.as_mut()).await; // check for a link to an encrypted file
        }

        /// Does not consent to overwriting an existing file.
        async fn save_as(&self, b: BufferId, path: &Path) -> Result<Saved, CmdError> {
            let cancel = CancelToken::detached();
            let asker = Asker::for_task(&self.core, cancel.clone())
                .expect("free")
                .expect("a window");
            let destination = write_path(&self.core, b, asker, path.to_owned()).expect("destination");
            save_as(&self.core, b, destination, &cancel).await
        }

        fn copies(&self) -> Vec<PathBuf> {
            let dir = self.read(|ed| save_copies::dir(ed.ext.get::<Dirs>().expect("directories").state()));
            let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
            entries.map(|entry| entry.path()).collect()
        }

        fn before_saving(&self, hook: impl Fn() + 'static) {
            self.pre_save(Scope::Global, move |_, _| hook());
        }

        fn pre_save(&self, scope: Scope, hook: impl Fn(&mut ned_core::Cx<'_>, BufferId) + 'static) {
            self.save_callback(
                scope,
                Callback::Rust(Rc::new(move |cx: &mut ned_core::Cx<'_>, args: &[Value]| {
                    hook(cx, args[0].as_buffer().expect("saving a buffer"));
                    Ok(Value::Nil)
                })),
            );
        }

        fn pre_save_task(&self, hook: impl Fn(AsyncCx, BufferId, CancelToken) -> ScriptTask + 'static) {
            self.save_callback(Scope::Global, Callback::Script(Rc::new(SaveHook(hook))));
        }

        fn save_callback(&self, scope: Scope, callback: Callback) {
            self.core
                .update(|cx| {
                    let ed = cx.editor();
                    let unit = ed.units.open("save-hook");
                    let mut reg = Registrar::new(ed, unit, OwnerClass::User);
                    reg.on(Subscription {
                        id: SubId::default(),
                        kind: EventKind::BufferPreSave,
                        priority: 0,
                        scope,
                        once: false,
                        is_async: false,
                        callback,
                        owner: unit,
                    });
                })
                .expect("free");
        }

        fn until(&self, what: &str, mut done: impl FnMut(&Fixture) -> bool) {
            let deadline = Instant::now() + PATIENCE;
            self.run(async {
                while !done(self) {
                    assert!(Instant::now() < deadline, "waited in vain for {what}");
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            });
        }

        fn settle(&self) {
            self.run(async { tokio::time::sleep(Duration::from_millis(60)).await });
        }

        fn window(&self) -> ViewId {
            self.read(|ed| ed.focused_frame().and_then(|f| ed.focused_view(f)))
                .expect("a window")
        }

        fn read<T>(&self, f: impl FnOnce(&Editor) -> T) -> T {
            self.core.read(|r| f(r.editor())).expect("the editor is free")
        }

        fn notices(&self, copy: &Path) -> usize {
            let path = visit::shown(copy);
            self.read(|ed| ed.messages.lines().filter(|m| m.contains(path.as_ref())).count())
        }

        /// A stale conflict flag or minor mode counts even if the banner's rows are gone.
        fn banner_shows(&self, b: BufferId) -> bool {
            let mode = self
                .read(|ed| ed.reg.modes.id(conflict::MODE))
                .expect("the banner's mode");
            self.core
                .update(|cx| {
                    let ed = cx.editor();
                    ed.flush(b);
                    ed.buffers.get(b).is_some_and(|buffer| {
                        let row = buffer
                            .decor()
                            .query(0..0, &DecorFilter::default())
                            .any(|(.., d)| matches!(d.kind, DecorKind::VirtualLines { .. }));
                        row || buffer.flags.contains(BufferFlags::CONFLICT) || buffer.minors.contains(&mode)
                    })
                })
                .expect("the editor is free")
        }

        fn find(&self, path: &Path) -> BufferId {
            self.run(visit::find(
                &self.core,
                self.window(),
                path,
                &CancelToken::detached(),
            ))
            .expect("the visit works")
        }

        fn assert_visit_mode(&self, name: &str, text: &str, expected: &str) {
            let buffer = self.find(&self.write(name, text.as_bytes()));
            self.read(|ed| {
                let mode = ed.buffers.get(buffer).expect("visited buffer").major;
                assert_eq!(
                    &**ed.reg.modes.name_of(mode).expect("major mode"),
                    expected,
                    "{name}"
                );
            });
        }

        fn noselect(&self, path: &Path) -> Result<BufferId, CmdError> {
            self.run(visit::find_noselect(&self.core, path, &CancelToken::detached()))
        }

        fn shown(&self) -> Option<BufferId> {
            let view = self.window();
            self.read(|ed| ed.views.get(view).map(|v| v.buffer))
        }

        fn find_settled(&self, path: &Path) -> BufferId {
            let b = self.find(path);
            self.wait_for_context(b);
            b
        }

        fn wait_for_context(&self, b: BufferId) {
            self.until("the file context", |f| {
                f.read(|ed| ned_core::files::context::context(ed, b).is_some())
            });
        }

        fn text(&self, b: BufferId) -> String {
            self.read(|ed| {
                let text = ed.buffers.get(b).map(|b| b.text().clone()).unwrap_or_default();
                text.slice(0..text.len()).to_string()
            })
        }

        fn modified(&self, b: BufferId) -> bool {
            self.read(|ed| ed.buffers.get(b).is_some_and(|b| b.modified()))
        }

        fn conflict(&self, b: BufferId) -> Option<Conflict> {
            self.read(|ed| sync::state(ed, b).and_then(|s| s.conflict().cloned()))
        }

        fn inject(&self, path: &Path, kind: ChangeKind) {
            self.core.services().watch.inject(FsBatch {
                changes: vec![FsChange {
                    path: path.to_path_buf(),
                    kind,
                }],
                rescan: false,
            });
        }

        fn insert(&self, b: BufferId, at: usize, text: &str) {
            self.core
                .update(|cx| cx.edit(b).expect("writable").insert(at, text).expect("inside"))
                .expect("the editor is free");
        }

        fn save(&self, b: BufferId) -> Result<Saved, CmdError> {
            self.run(save(&self.core, b, &CancelToken::detached()))
        }

        fn resolve(&self, b: BufferId, how: Resolution) -> Result<(), CmdError> {
            self.run(resolve(&self.core, b, how, &CancelToken::detached()))
        }

        fn undo(&self) {
            let view = self.window();
            self.core
                .update(|cx| undo(cx, view, 1, false))
                .expect("the editor is free")
                .expect("an undo");
        }

        fn heads(&self) -> Vec<usize> {
            let view = self.window();
            self.read(|ed| {
                ed.views
                    .get(view)
                    .map(|v| v.sels.as_slice().iter().map(|s| s.head).collect())
                    .unwrap_or_default()
            })
        }

        fn put_cursors(&self, heads: &[usize]) {
            let view = self.window();
            self.core
                .update(|cx| {
                    let ed = cx.editor();
                    ed.flush(ed.views.get(view).map(|v| v.buffer).expect("a buffer"));
                    let v = ed.views.get_mut(view).expect("the window");
                    let mut set = SelectionSet::new(heads[0]);
                    for &head in &heads[1..] {
                        set.add(Selection::at(head));
                    }
                    v.sels = set;
                })
                .expect("the editor is free");
        }

        fn disk(&self, path: &Path) -> Vec<u8> {
            std::fs::read(path).expect("the file reads")
        }
    }

    #[test]
    fn list_locations_follow_the_surviving_visit_through_an_alias() {
        use ned_core::list::{
            FileRef, LocPos, Target, Visit,
            target::{Flash, visit_resolved},
        };

        let f = Fixture::new("list-alias");
        let path = f.write("source.txt", b"first\nsecond\n");
        let alias = f.path("alias.txt");
        if !ned_platform::test_tools::symlink_or_skip(&path, &alias) {
            return;
        }
        let view = f.window();
        let list = f.read(|ed| ed.views[view].buffer);
        let (b, _) = f.core.update(|cx| visit::visit(cx, &path)).expect("free");
        let target = Target::Location {
            file: FileRef::Path(alias),
            at: LocPos::Byte(6),
            end: None,
        };
        f.run(async {
            let mut following =
                std::pin::pin!(visit_resolved(&f.core, list, target, Visit::Here, Flash::Never));
            // Resolve the alias while the first visit is still waiting for its contents.
            f.io_step(following.as_mut()).await;
            f.io_step(following.as_mut()).await;
            f.io_step(following.as_mut()).await;
            assert!(futures_util::poll!(&mut following).is_pending());
            assert_eq!(f.read(|ed| ed.views[view].buffer), list);
            visit::load(&f.core, b, &CancelToken::never())
                .await
                .expect("load");
            following.await.expect("follow the list location");
        });
        assert_eq!(f.read(|ed| ed.views[view].buffer), b);
        assert_eq!(f.heads(), [6]);
    }

    #[test]
    fn save_as_while_checking_an_alias_invalidates_the_merge() {
        let f = Fixture::new("alias-save-as");
        let path = f.write("original.txt", b"old\n");
        let link = f.path("alias.txt");
        if !ned_platform::test_tools::symlink_or_skip(&path, &link) {
            return;
        }
        let b = f.find(&path);
        f.insert(b, 0, "new ");
        let other = f.path("other.txt");
        let cancel = CancelToken::detached();
        f.run(async {
            let mut opening = std::pin::pin!(visit::find(&f.core, f.window(), &link, &cancel));
            // Finish the directory check, identity lookup and the original name's stat.
            // Leave the visit suspended before it can use that last answer.
            f.io_step(opening.as_mut()).await;
            f.io_step(opening.as_mut()).await;
            f.io_step(opening.as_mut()).await;
            let asker = Asker::for_task(&f.core, cancel.clone())
                .expect("free")
                .expect("a window");
            let dest = write_path(&f.core, b, asker, other.clone()).expect("destination");
            save_as(&f.core, b, dest, &cancel).await.expect("save as");
            assert!(matches!(opening.await, Err(CmdError::Cancelled)));
        });
        assert_eq!(f.disk(&other), b"new old\n");
        assert_eq!(f.read(|ed| ed.buffers.visiting(&other)), Some(b));
        let reopened = f.find(&link);
        assert_ne!(reopened, b);
        assert_eq!(f.text(reopened), "old\n");
    }

    #[test]
    fn an_edit_during_the_disk_check_keeps_the_visit_alive() {
        use ned_core::edit_session::{Placement, wait_at};
        use ned_core::prompt::buffer;

        let f = Fixture::new("session-edit");
        let path = f.write("message.txt", b"first\n");
        set_long_ago(&path);
        let b = f.find(&path);
        f.write("message.txt", b"other\n");
        set_long_ago(&path);
        let leaving = CancelToken::detached();
        f.run(async {
            let mut session = std::pin::pin!(wait_at(
                &f.core,
                path.clone(),
                ned_base::CallerId::default(),
                None,
                Placement::Selected,
                &leaving,
            ));
            f.io_step(session.as_mut()).await; // refuse a directory before opening a session
            f.io_step(session.as_mut()).await; // visit the path before comparing its contents
            let stat = f.hold_io();
            assert!(futures_util::poll!(&mut session).is_pending());
            f.insert(b, 0, "mine ");
            stat.await;
            let question = async {
                loop {
                    assert_eq!(f.read(|ed| ed.buffers.visiting(&path)), Some(b));
                    if f.read(|ed| buffer::innermost(ed, ed.focused_frame().expect("frame")).is_some()) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            };
            tokio::select! {
                result = &mut session => panic!("session ended before asking: {result:?}"),
                result = tokio::time::timeout(PATIENCE, question) => result.expect("ask before discarding"),
            }
            leaving.cancel();
            assert!(matches!(session.await, Err(CmdError::Cancelled)));
        });
        assert_eq!(f.text(b), "mine first\n");
        assert!(f.modified(b));
    }

    #[test]
    fn a_new_file_with_a_deleted_files_id_opens_by_itself() {
        let f = Fixture::new("reused-id");
        let gone = f.write("gone.txt", b"one\n");
        let b = f.find_settled(&gone);
        f.insert(b, 0, "mine ");
        // Renaming and overwriting simulates ID reuse before the watch reports deletion.
        let new = f.path("new.txt");
        std::fs::rename(&gone, &new).expect("the old name goes");
        f.write("new.txt", b"another file\n");
        let other = f.find_settled(&new);
        assert_ne!(other, b, "new.txt is another file");
        assert_eq!(f.text(other), "another file\n");
        assert_eq!(f.text(b), "mine one\n");
        assert_eq!(
            f.read(|ed| ed.buffers.visiting(&gone)),
            Some(b),
            "the edits keep their name"
        );
    }

    #[test]
    fn a_picture_does_not_follow_a_move_to_a_reused_name() {
        use ned_core::image;

        let f = Fixture::new("picture-moved");
        let path = f.write("a.svg", b"<svg/>");
        let b = f.find_settled(&path);
        f.core
            .update(|cx| image::show(cx.editor(), b, image::Display::fit(path.as_path())))
            .expect("show the picture");
        let to = f.path("b.svg");
        std::fs::rename(&path, &to).expect("first move");
        std::fs::rename(&to, f.path("c.svg")).expect("second move");
        f.write("b.svg", b"<svg>other</svg>");
        f.inject(&to, ChangeKind::Renamed { from: path.clone() });
        f.until("the rename check", |f| {
            f.read(|ed| {
                ed.buffers.visiting(&to).is_some()
                    || ed.messages.lines().any(|s| s.contains("deleted on disk"))
            })
        });
        f.read(|ed| {
            assert_eq!(ed.buffers.visiting(&path), Some(b));
            assert_eq!(
                image::display(ed, b).expect("picture").source.as_ref(),
                path.as_path()
            );
        });
    }

    #[test]
    fn a_file_renamed_outside_keeps_its_buffer_and_its_edits() {
        let f = Fixture::new("renamed-outside");
        let old = f.write("old.txt", b"one\n");
        let b = f.find_settled(&old);
        f.insert(b, 0, "mine ");
        let new = f.path("new.txt");
        std::fs::rename(&old, &new).expect("renamed");
        assert_eq!(f.find_settled(&new), b);
        assert_eq!(f.text(b), "mine one\n");
        assert_eq!(f.read(|ed| ed.buffers.visiting(&new)), Some(b));
    }

    #[test]
    fn undecodable_bytes_open_raw_and_reopen_in_their_encoding() {
        let f = Fixture::new("raw");
        let path = f.write("latin1.txt", b"caf\xe9\n");
        let view = f.window();
        let loaded = f.run(async {
            let (b, _) = f.core.update(|cx| visit::visit(cx, &path)).expect("free");
            f.core
                .update(|cx| cx.editor().show_buffer(view, b))
                .expect("free");
            (b, visit::load(&f.core, b, &CancelToken::detached()).await)
        });
        let (b, loaded) = loaded;
        assert_eq!(loaded.expect("a raw view"), Loaded::Raw);
        assert_eq!(f.text(b), "caf\\351\n");
        assert!(f.read(|ed| {
            ed.buffers
                .get(b)
                .is_some_and(|b| b.flags.contains(BufferFlags::READ_ONLY))
        }));
        f.save(b).expect_err("a raw view is never saved");
        let wrong = f.run(set_encoding(&f.core, b, "shift_jis", &CancelToken::detached()));
        assert!(wrong.is_err(), "the bytes are no Shift_JIS");
        let emacs = f.run(set_encoding(&f.core, b, "latin-1", &CancelToken::detached()));
        assert!(emacs.is_err(), "Emacs' coding-system names are not ned's");
        f.run(set_encoding(
            &f.core,
            b,
            "Western (Windows 1252)",
            &CancelToken::detached(),
        ))
        .expect("reopened");
        assert_eq!(f.text(b), "café\n");
        assert!(!f.read(|ed| {
            ed.buffers
                .get(b)
                .is_some_and(|b| b.flags.contains(BufferFlags::READ_ONLY))
        }));
        assert!(!f.modified(b));
        f.insert(b, 0, "un ");
        f.save(b).expect("saved in Windows 1252");
        assert_eq!(f.disk(&path), b"un caf\xe9\n");
        f.insert(b, 0, "\u{2192} ");
        f.save(b).expect_err("Windows 1252 has no arrow");
    }

    #[test]
    fn a_first_save_waits_for_editorconfig_even_after_typing() {
        let f = Fixture::new("new-early-save");
        f.write(
            ".editorconfig",
            b"root = true\n[*.txt]\ncharset = utf-8-bom\nend_of_line = crlf\n",
        );
        let path = f.path("new.txt");
        let b = f.find(&path);
        f.insert(b, 0, "one\ntwo\n");
        let ran = Rc::new(std::cell::Cell::new(false));
        let hook = Rc::clone(&ran);
        f.before_saving(move || hook.set(true));

        // Drive the save while the visit's context task stays on the idle LocalSet.
        LocalSet::new().block_on(&f.rt, async {
            let stop = CancelToken::detached();
            let mut saving = std::pin::pin!(save(&f.core, b, &stop));
            f.io_step(saving.as_mut()).await; // the first disk check
            f.io_step(saving.as_mut()).await;
            assert!(!ran.get(), "save hooks need the file's settings too");
            stop.cancel();
            assert!(matches!(saving.await, Err(CmdError::Cancelled)));
        });
        assert!(!path.exists());
        assert!(f.modified(b));
        assert_eq!(f.save(b).expect("retry"), Saved::Written);
        assert!(ran.get());
        assert_eq!(f.disk(&path), b"\xef\xbb\xbfone\r\ntwo\r\n");
        assert_eq!(f.text(b), "one\ntwo\n");
        assert!(!f.modified(b));
    }

    #[test]
    fn first_save_as_keeps_the_new_files_format_after_cancellation() {
        let f = Fixture::new("new-early-save-as");
        f.write(".project", b"");
        f.write(
            ".editorconfig",
            b"root = true\n[new.txt]\ncharset = utf-8-bom\nend_of_line = crlf\n",
        );
        let source = f.path("new.txt");
        let copy = f.path("copy.txt");
        let b = f.find(&source);
        f.insert(b, 0, "one\ntwo\n");
        let ran = Rc::new(std::cell::Cell::new(false));
        let hook = Rc::clone(&ran);
        f.before_saving(move || hook.set(true));
        // Leave the visit's lookup on the original LocalSet while cancelling Save As.
        LocalSet::new().block_on(&f.rt, async {
            let stop = CancelToken::detached();
            let asker = f.read(|ed| Asker::focused(ed, stop.clone())).expect("a window");
            let dest = write_path(&f.core, b, asker, copy.clone()).expect("destination");
            let mut saving = std::pin::pin!(save_as(&f.core, b, dest, &stop));
            f.io_step(saving.as_mut()).await; // check the destination link
            f.io_step(saving.as_mut()).await; // destination stat
            f.io_step(saving.as_mut()).await; // allow the destination root and rules to finish
            f.io_step(saving.as_mut()).await;
            assert!(futures_util::poll!(&mut saving).is_pending());
            assert!(!ran.get(), "the source format is still undecided");
            stop.cancel();
            assert!(matches!(saving.await, Err(CmdError::Cancelled)));
        });
        assert!(!copy.exists());
        assert!(f.modified(b));
        assert_eq!(f.run(f.save_as(b, &copy)).expect("retry"), Saved::Written);
        assert!(ran.get());
        assert_eq!(f.disk(&copy), b"\xef\xbb\xbfone\r\ntwo\r\n");
        assert!(!source.exists());
    }

    #[test]
    fn late_defaults_leave_an_explicit_choice_and_a_deleted_file_alone() {
        use ned_core::files::context::new_file_meta_of;

        let f = Fixture::new("new-format");
        f.write(".editorconfig", b"root = true\n[*.txt]\ncharset = utf-8-bom\n");
        let path = f.path("new.txt");
        let new = f.find(&path);
        f.run(set_encoding(&f.core, new, "UTF-8", &CancelToken::detached()))
            .expect("choose the provisional encoding");
        f.wait_for_context(new);
        f.insert(new, 0, "plain\n");
        f.save(new).expect("save");
        assert_eq!(f.disk(&path), b"plain\n");

        let empty = f.write("empty.txt", b"");
        let old = f.find_settled(&empty);
        std::fs::remove_file(&empty).expect("deleted");
        assert_eq!(
            f.run(sync::check(&f.core, old)).expect("check"),
            sync::Checked::Deleted
        );
        f.core
            .update(|cx| new_file_meta_of(cx.editor(), old))
            .expect("free");
        assert!(!f.read(|ed| ed.buffers.get(old).expect("open").meta().bom));
    }

    #[test]
    fn a_save_keeps_the_line_breaks_of_a_file_that_mixes_them() {
        let f = Fixture::new("mixed-eol");
        let progress = &b"10%\r20%\r30%\r100%\ndone\nnext\n"[..];
        let mail = &b"From: a\r\nTo: b\r\n\r\nbody\nmore\n"[..];
        // The lone LF falls outside the sample used to detect line endings.
        let mut streamed = b"a line\r\n".repeat(visit::FIRST_PART as usize / 8 + 1);
        streamed.extend_from_slice(b"last\n");
        for (name, bytes, eol) in [
            ("progress.log", progress, Eol::Cr),
            ("mail.txt", mail, Eol::CrLf),
            ("long.txt", &streamed, Eol::CrLf),
        ] {
            let path = f.write(name, bytes);
            let b = f.find_settled(&path);
            f.until("the whole file", |f| {
                f.read(|ed| {
                    ed.buffers
                        .get(b)
                        .is_some_and(|b| !b.flags.contains(BufferFlags::LOADING))
                })
            });
            assert_eq!(f.read(|ed| ed.buffers.get(b).expect("the file").meta().eol), eol);
            for typed in ["x", "xx"] {
                f.insert(b, 0, "x");
                f.save(b).expect("saved");
                assert!(
                    f.disk(&path) == [typed.as_bytes(), bytes].concat(),
                    "{name}: only the typed text changed"
                );
            }
        }
        let path = f.write("now-pure.txt", b"a\r\nb\r\nc\r\nd\n");
        let b = f.find_settled(&path);
        f.insert(b, f.text(b).len() - 1, "\r");
        f.save(b).expect("the last LF is now a CRLF");
        f.insert(b, 0, "pasted\n");
        f.save(b).expect("saved");
        assert_eq!(f.disk(&path), b"pasted\r\na\r\nb\r\nc\r\nd\r\n");

        let path = f.write("crlf.txt", b"a\r\nb\r\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "pasted\n");
        f.save(b).expect("saved");
        assert_eq!(
            f.disk(&path),
            b"pasted\r\na\r\nb\r\n",
            "a file of one line ending keeps to it"
        );
    }

    #[test]
    fn cr_files_save_pasted_breaks_as_they_will_reopen() {
        let f = Fixture::new("cr-paste");
        let path = f.write("classic.txt", b"a\rb\r");
        let b = f.find_settled(&path);
        for (at, added, expected) in [(2, "X\r\n", "a\rX\rb\r"), (0, "y", "ya\rX\rb\r")] {
            f.insert(b, at, added);
            f.save(b).expect("saved");
            let disk = f.disk(&path);
            assert_eq!(disk, expected.as_bytes());
            let (reopened, _) = ned_core::files::encoding::decode(&disk).expect("decoded");
            f.read(|ed| assert_eq!(sync::state(ed, b).expect("synced").base(), &reopened));
        }
    }

    #[test]
    fn the_line_ending_a_mixed_file_shows_converts_it_when_chosen() {
        let f = Fixture::new("mixed-eol-chosen");
        let set = |b, name| {
            f.run(set_encoding(&f.core, b, name, &CancelToken::detached()))
                .expect("set");
        };
        let path = f.write("lf.txt", b"a\nb\r\nc\r\n");
        let b = f.find_settled(&path);
        set(b, "LF");
        assert_eq!(f.text(b), "a\nb\nc\n");
        assert!(f.modified(b), "the conversion is a change to save");
        f.save(b).expect("saved");
        assert_eq!(f.disk(&path), b"a\nb\nc\n");
        let version = f.read(|ed| ed.buffers.get(b).expect("the file").version());
        set(b, "LF");
        assert!(!f.modified(b), "nothing is left to convert");
        assert_eq!(
            f.read(|ed| ed.buffers.get(b).expect("the file").version()),
            version
        );

        let path = f.write("crlf.txt", b"a\r\nb\r\nc\r\nd\n");
        let b = f.find_settled(&path);
        set(b, "UTF-8 with BOM");
        set(b, "UTF-8");
        assert_eq!(f.text(b), "a\r\nb\r\nc\r\nd\n", "an encoding converts none");
        set(b, "CRLF");
        assert_eq!(f.text(b), "a\r\nb\r\nc\r\nd\r\n");
        f.insert(b, 0, "pasted\n");
        f.save(b).expect("saved");
        assert_eq!(
            f.disk(&path),
            b"pasted\r\na\r\nb\r\nc\r\nd\r\n",
            "from now on every line break is a CRLF"
        );
    }

    #[test]
    fn a_line_ending_chosen_again_after_an_undo_converts_again() {
        let f = Fixture::new("eol-again");
        for (name, bytes, ending, expected) in [
            ("crlf.txt", "a\r\nb\r\n", "LF", "a\nb\n"),
            ("cr.txt", "a\rb\r", "CRLF", "a\r\nb\r\n"),
            ("mixed.txt", "a\rb\rc\rd\n", "LF", "a\nb\nc\nd\n"),
        ] {
            let path = f.write(name, bytes.as_bytes());
            let b = f.find_settled(&path);
            let original = f.text(b);
            let set = || {
                f.run(set_encoding(&f.core, b, ending, &CancelToken::detached()))
                    .expect("set");
            };
            set();
            assert_eq!(f.text(b), expected);
            f.undo();
            assert_eq!(f.text(b), original);
            set();
            assert_eq!(f.text(b), expected, "{name}");
            f.save(b).expect("saved");
            assert_eq!(f.disk(&path), expected.as_bytes());
        }
    }

    #[test]
    fn a_utf16_file_that_lost_its_mark_is_read_as_a_visit_reads_it() {
        let f = Fixture::new("utf16-to-utf8");
        let path = f.write("u.txt", b"\xff\xfeh\0i\0\n\0");
        let b = f.find_settled(&path);
        assert_eq!(f.text(b), "hi\n");
        // Test odd and even lengths. Only the even length could still decode as UTF-16.
        for text in ["hello world!\n", "hello world\n"] {
            f.write("u.txt", text.as_bytes());
            f.inject(&path, ChangeKind::Modified);
            f.until("the reload", |f| f.text(b) != "hi\n");
            assert_eq!(f.text(b), text);
            f.write("u.txt", b"\xff\xfeh\0i\0\n\0");
            f.inject(&path, ChangeKind::Modified);
            f.until("the mark", |f| f.text(b) == "hi\n");
        }
        f.write("u.txt", b"hello world\n");
        f.run(revert(
            &f.core,
            b,
            RevertOpts::default(),
            &CancelToken::detached(),
        ))
        .expect("reverted");
        assert_eq!(f.text(b), "hello world\n");
        f.insert(b, 5, ",");
        f.save(b).expect("saved");
        assert_eq!(f.disk(&path), b"hello, world\n");

        // An explicit encoding survives a reload even without a byte order mark.
        let path = f.write("chosen.txt", b"h\0i\0\n\0");
        let b = f.find_settled(&path);
        f.run(reopen_in(&f.core, b, "UTF-16 LE", &CancelToken::detached()))
            .expect("reopened");
        assert_eq!(f.text(b), "hi\n");
        f.write("chosen.txt", b"h\0o\0\n\0");
        f.inject(&path, ChangeKind::Modified);
        f.until("the reload", |f| f.text(b) == "ho\n");
        f.run(set_encoding(
            &f.core,
            b,
            "UTF-16 LE with BOM",
            &CancelToken::detached(),
        ))
        .expect("mark selected");
        f.save(b).expect("saved");
        assert_eq!(f.disk(&path), b"\xff\xfeh\0o\0\n\0");
        f.write("chosen.txt", b"h\0a\0\n\0");
        f.inject(&path, ChangeKind::Modified);
        f.until("the unmarked reload", |f| f.text(b) == "ha\n");
    }

    #[test]
    fn revert_and_reload_follow_a_new_mark_after_an_explicit_reopen() {
        let f = Fixture::new("new-bom");
        let path = f.write("u.txt", b"A\0");
        let b = f.find_settled(&path);
        let cancel = CancelToken::detached();
        f.run(reopen_in(&f.core, b, "UTF-16 LE", &cancel))
            .expect("reopened");
        assert_eq!(f.text(b), "A");

        f.write("u.txt", b"\xef\xbb\xbfB");
        f.run(revert(&f.core, b, RevertOpts::default(), &cancel))
            .expect("reverted");
        assert_eq!(f.text(b), "B");
        f.insert(b, 1, "!");
        f.save(b).expect("saved");
        assert_eq!(f.disk(&path), b"\xef\xbb\xbfB!");

        f.run(reopen_in(&f.core, b, "windows-1252", &cancel))
            .expect("explicit reopen");
        assert_eq!(
            f.text(b),
            "\u{ef}\u{bb}\u{bf}B!",
            "mark bytes read as Windows 1252"
        );
        f.write("u.txt", b"\xfe\xff\0C");
        f.inject(&path, ChangeKind::Modified);
        f.until("the reload", |f| f.text(b) == "C");
        f.insert(b, 1, "!");
        f.save(b).expect("saved");
        assert_eq!(f.disk(&path), b"\xfe\xff\0C\0!");
    }

    fn check_bounded_commit(f: &Fixture, b: BufferId, before: ned_base::Version, max: usize) {
        let change = f.read(|ed| {
            ed.buffers
                .get(b)
                .expect("the file")
                .changes()
                .since(before)
                .expect("commit")
        });
        assert!((1..=max).contains(&change.edits().len()));
        let mut edits = ned_text::ChangeSet::builder(change.len_before());
        for edit in change.edits() {
            edits.replace(edit.at.clone(), &edit.text);
        }
        assert!(
            change == edits.build(),
            "the commit retained more than the bounded edits"
        );
    }

    #[test]
    fn a_bulk_line_ending_conversion_maps_cursors_and_commits_one_edit() {
        let f = Fixture::new("bulk-eol");
        let text = "éx\n".repeat(10_000);
        let b = f.find(&f.write("lines.txt", text.as_bytes()));
        let before = f.read(|ed| ed.buffers.get(b).expect("the file").version());
        f.put_cursors(&[402, 16_002]);
        f.run(set_encoding(&f.core, b, "CRLF", &CancelToken::never()))
            .expect("change");
        assert_eq!(f.heads(), [502, 20_002]);
        check_bounded_commit(&f, b, before, 1);
        f.undo();
        assert_eq!(f.text(b), text);
        assert_eq!(f.heads(), [402, 16_002], "both cursors come back");
        let view = f.window();
        f.core
            .update(|cx| redo(cx, view, 1))
            .expect("free")
            .expect("a redo");
        assert_eq!(f.heads(), [502, 20_002], "a redo brings them back too");
        f.put_cursors(&[502, 5002, 20_002]);
        f.undo();
        assert_eq!(f.text(b), text);
        assert_eq!(f.heads().len(), 1, "cursors left or added meanwhile stay so");
    }

    #[test]
    fn a_bulk_reload_maps_cursors_but_only_commits_the_joined_edits() {
        let f = Fixture::new("bulk-reload");
        let old: String = (0..5000).map(|i| format!("old {i}\nkept {i}\n")).collect();
        let new = old.replace("old ", "longer ");
        let path = f.write("lines.txt", old.as_bytes());
        let b = f.find(&path);
        let before = f.read(|ed| ed.buffers.get(b).expect("the file").version());
        let heads = |s: &str| {
            [
                s.find("kept 0\n").expect("kept line") + 2,
                s.find("kept 1500\n").expect("kept line"),
                s.find("kept 3000\n").expect("kept line") + 2,
            ]
        };
        f.put_cursors(&heads(&old));
        let view = f.window();
        let mark = |s: &str| s.find("kept 3000\n").expect("kept line");
        f.core
            .update(|cx| {
                let sels = &mut cx.editor().views[view].sels;
                sels.update(|i, sel| sel.mark = (i == 2).then(|| mark(&old)));
                sels.set_region(ned_text::RegionState::Active);
            })
            .expect("free");
        f.write("lines.txt", new.as_bytes());
        f.run(revert(&f.core, b, RevertOpts::default(), &CancelToken::never()))
            .expect("change");
        assert_eq!(f.heads(), heads(&new));
        assert_eq!(
            f.read(|ed| ed.views[view].sels.as_slice()[2].mark),
            Some(mark(&new))
        );
        check_bounded_commit(&f, b, before, ned_core::files::diff::MAX_EDITS);
        f.undo();
        assert_eq!(f.text(b), old);
        assert_eq!(f.heads(), heads(&old));
    }

    #[test]
    fn a_second_disk_change_invalidates_take_disk_during_planning() {
        let f = Fixture::new("conflict-replaced");
        let path = f.write("notes.txt", b"first\n");
        let b = f.find(&path);
        f.insert(b, 0, "mine ");
        f.write("notes.txt", b"second\n");
        set_long_ago(&path);
        f.run(async {
            assert_eq!(
                sync::check(&f.core, b).await.expect("check"),
                sync::Checked::Conflict
            );
            let cancel = CancelToken::detached();
            let mut taking = std::pin::pin!(resolve(&f.core, b, Resolution::TakeDisk, &cancel));
            f.plan_resolution(taking.as_mut()).await;
            f.write("notes.txt", b"third version\n");
            assert_eq!(
                sync::check(&f.core, b).await.expect("recheck"),
                sync::Checked::Conflict
            );
            assert!(taking.await.is_err());
        });
        assert_eq!(f.text(b), "mine first\n");
        assert!(f.banner_shows(b));
        f.resolve(b, Resolution::TakeDisk).expect("retry");
        assert_eq!(f.text(b), "third version\n");
    }

    #[test]
    fn a_conflict_plan_does_not_discard_a_bom_choice() {
        for (name, how) in [
            ("take-bom", Resolution::TakeDisk),
            ("base-bom", Resolution::Base),
            ("merge-bom", Resolution::Merge),
        ] {
            let f = Fixture::new(name);
            let path = f.write("notes.txt", b"first\n");
            let b = f.find_settled(&path);
            f.insert(b, 0, "mine ");
            f.write("notes.txt", b"second\n");
            set_long_ago(&path);
            f.run(async {
                assert_eq!(
                    sync::check(&f.core, b).await.expect("check"),
                    sync::Checked::Conflict
                );
                let cancel = CancelToken::detached();
                let mut choosing = std::pin::pin!(resolve(&f.core, b, how, &cancel));
                f.plan_resolution(choosing.as_mut()).await;
                set_encoding(&f.core, b, "UTF-8 with BOM", &cancel)
                    .await
                    .expect("chosen");
                assert!(choosing.await.is_err());
            });
            assert!(f.read(|ed| ed.buffers.get(b).expect("buffer").meta().bom));
            assert_eq!(f.text(b), "mine first\n");
            assert_eq!(f.disk(&path), b"second\n");
            assert!(f.banner_shows(b));
        }
    }

    #[test]
    fn a_change_after_an_undecodable_one_is_read_in_the_file_s_own_encoding() {
        let f = Fixture::new("raw-keeps-encoding");
        // Valid Shift JIS, invalid UTF-8.
        let path = f.write("notes.txt", b"\x93\xfa\n");
        let b = f.find_settled(&path);
        f.run(set_encoding(&f.core, b, "Shift JIS", &CancelToken::detached()))
            .expect("reopened");
        assert_eq!(f.text(b), "日\n");
        f.insert(b, 0, "mine ");
        f.write("notes.txt", b"\x82\n");
        f.run(sync::check(&f.core, b)).expect("check");
        assert!(f.conflict(b).expect("the conflict").raw);
        f.resolve(b, Resolution::KeepBuffer).expect("kept");
        f.write("notes.txt", b"\x96\x7b\n");
        f.run(sync::check(&f.core, b)).expect("check");
        let conflict = f.conflict(b).expect("the conflict");
        assert_eq!(
            conflict.theirs.slice(0..conflict.theirs.len()).to_string(),
            "本\n"
        );
        assert!(!conflict.raw);
    }

    fn conflicting(name: &str) -> (Fixture, PathBuf, BufferId) {
        let f = Fixture::new(name);
        let path = f.write("notes.txt", b"first\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        f.write("notes.txt", b"second\n");
        f.run(async {
            let checked = sync::check(&f.core, b).await.expect("check");
            assert_eq!(checked, sync::Checked::Conflict);
        });
        (f, path, b)
    }

    #[test]
    fn a_conflict_updates_the_banner_without_repeating_the_message() {
        let (f, path, b) = conflicting("conflict-message");
        let notices = f.notices(&path);
        assert!(notices > 0);
        f.write("notes.txt", b"third version\n");
        assert_eq!(f.run(sync::check(&f.core, b)).unwrap(), sync::Checked::Conflict);
        assert_eq!(f.conflict(b).unwrap().theirs, Text::from("third version\n"));
        assert!(f.banner_shows(b));
        assert_eq!(f.notices(&path), notices);
    }

    #[test]
    fn a_choice_that_writes_over_the_file_covers_only_the_change_the_banner_showed() {
        for (name, how) in [
            ("base-unseen", Resolution::Base),
            ("keep-unseen", Resolution::KeepBuffer),
        ] {
            let (f, path, b) = conflicting(name);
            f.run(async {
                let cancel = CancelToken::detached();
                let mut choosing = std::pin::pin!(resolve(&f.core, b, how, &cancel));
                let look = f.hold_io();
                assert!(futures_util::poll!(&mut choosing).is_pending());
                f.write("notes.txt", b"third version\n");
                look.await;
                let refused = choosing.await.expect_err("another change came");
                assert!(refused.to_string().contains("changed meanwhile"), "{refused}");
            });
            assert_eq!(f.disk(&path), b"third version\n");
            assert_eq!(f.text(b), "mine first\n");
            assert!(f.banner_shows(b), "the newest change is still to settle");
            f.resolve(b, how).expect("chosen again");
            assert!(!f.banner_shows(b));
        }
    }

    #[test]
    fn taking_the_disk_text_spares_an_edit_made_during_its_check() {
        let (f, _, b) = conflicting("take-edited");
        f.run(async {
            let cancel = CancelToken::detached();
            let mut taking = std::pin::pin!(resolve(&f.core, b, Resolution::TakeDisk, &cancel));
            let look = f.hold_io();
            assert!(futures_util::poll!(&mut taking).is_pending());
            f.insert(b, 0, "more of ");
            look.await;
            assert!(taking.await.is_err());
        });
        assert_eq!(f.text(b), "more of mine first\n");
        assert!(f.banner_shows(b));
        f.resolve(b, Resolution::TakeDisk).expect("taken now");
        assert_eq!(f.text(b), "second\n");
    }

    #[test]
    fn the_base_s_save_stops_at_a_change_reported_while_it_waits() {
        let (f, path, b) = conflicting("base-waits");
        f.run(async {
            let cancel = CancelToken::detached();
            let earlier = save_turn(&f.core, b, &cancel).await.expect("the turn");
            let mut restoring = std::pin::pin!(resolve(&f.core, b, Resolution::Base, &cancel));
            f.plan_resolution(restoring.as_mut()).await;
            assert!(futures_util::poll!(&mut restoring).is_pending());
            assert!(f.banner_shows(b));
            f.write("notes.txt", b"third version\n");
            let checked = sync::check(&f.core, b).await.expect("check");
            assert_eq!(checked, sync::Checked::Conflict);
            drop(earlier);
            assert!(restoring.await.is_err());
        });
        assert_eq!(f.disk(&path), b"third version\n");
        assert_eq!(
            f.text(b),
            "mine first\n",
            "an interrupted restore keeps the draft"
        );
        assert!(f.banner_shows(b));
    }

    #[test]
    fn an_older_check_cannot_settle_a_newer_conflict() {
        let (f, _, b) = conflicting("older-check");
        // The older check sees the buffer's own text, which would normally clear the conflict.
        f.write("notes.txt", b"mine first\n");
        f.run(async {
            let mut older = std::pin::pin!(sync::check(&f.core, b));
            f.io_step(older.as_mut()).await; // the stat
            f.io_step(older.as_mut()).await; // the bytes
            let compare = f.hold_worker(Prio::Background);
            assert!(futures_util::poll!(&mut older).is_pending());
            compare.await;
            f.write("notes.txt", b"third version\n");
            let newer = sync::check(&f.core, b).await.expect("check");
            assert_eq!(newer, sync::Checked::Conflict);
            older.await.expect("check");
        });
        assert!(f.modified(b), "the file does not hold the buffer's text");
        assert!(f.banner_shows(b));
        let theirs = f.conflict(b).expect("the conflict").theirs;
        assert_eq!(theirs.slice(0..theirs.len()).to_string(), "third version\n");
    }

    #[test]
    fn an_undecodable_change_kept_away_is_no_base_to_go_back_to() {
        let f = Fixture::new("raw-base");
        let path = f.write("notes.txt", b"first\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        f.write("notes.txt", b"\xff\n");
        f.run(sync::check(&f.core, b)).expect("check");
        f.resolve(b, Resolution::KeepBuffer).expect("kept");
        f.write("notes.txt", b"theirs\n");
        f.run(sync::check(&f.core, b)).expect("check");
        for how in [Resolution::Base, Resolution::Merge] {
            let refused = f.resolve(b, how).expect_err("the base is no text");
            assert!(refused.to_string().contains("could not be verified"), "{refused}");
            assert_eq!(f.disk(&path), b"theirs\n");
            assert_eq!(f.text(b), "mine first\n");
            assert!(f.banner_shows(b));
        }
        // Literal `\377` differs from byte 0xff.
        f.write("notes.txt", b"\\377\n");
        f.run(sync::check(&f.core, b)).expect("check");
        assert!(f.banner_shows(b));
        f.resolve(b, Resolution::KeepBuffer).expect("kept");
        f.write("notes.txt", b"theirs again\n");
        f.run(sync::check(&f.core, b)).expect("check");
        f.resolve(b, Resolution::Base).expect("the base is text again");
        assert_eq!(f.disk(&path), b"\\377\n");
    }

    #[test]
    fn a_merge_takes_the_encoding_and_line_ending_only_the_disk_changed() {
        let f = Fixture::new("merge-meta");
        let text = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let theirs = text.replace('9', "nine");
        let merged = text.replace('1', "one").replace('9', "nine");
        let bom = |text: &str| ["\u{feff}", text].concat().into_bytes();
        let utf16 = |text: &str| -> Vec<u8> {
            "\u{feff}"
                .encode_utf16()
                .chain(text.encode_utf16())
                .flat_map(u16::to_le_bytes)
                .collect()
        };
        let crlf = |text: &str| text.replace('\n', "\r\n");
        let cases = [
            (None, bom(&theirs), bom(&merged)),
            (None, utf16(&theirs), utf16(&merged)),
            (Some("UTF-8"), utf16(&theirs), merged.clone().into_bytes()),
            (Some("CRLF"), bom(&theirs), bom(&crlf(&merged))),
            (Some("UTF-8 with BOM"), theirs.clone().into_bytes(), bom(&merged)),
            (Some("UTF-8 with BOM"), utf16(&theirs), bom(&merged)),
        ];
        for (n, (chosen, disk, saved)) in cases.into_iter().enumerate() {
            let name = format!("m{n}.txt");
            let path = f.write(&name, text.as_bytes());
            let b = f.find_settled(&path);
            if let Some(chosen) = chosen {
                f.run(set_encoding(&f.core, b, chosen, &CancelToken::detached()))
                    .expect("chosen");
            }
            f.core
                .update(|cx| {
                    cx.edit(b)
                        .expect("writable")
                        .replace(0..1, "one")
                        .expect("inside")
                })
                .expect("free");
            f.write(&name, &disk);
            f.inject(&path, ChangeKind::Modified);
            f.until("the conflict", |f| f.conflict(b).is_some());
            f.resolve(b, Resolution::Merge).expect("merged");
            if chosen != Some("CRLF") {
                assert_eq!(f.text(b), merged, "{name}");
            }
            f.save(b).expect("saved");
            if chosen == Some("CRLF") {
                let bytes = f.disk(&path);
                assert!(bytes.starts_with(b"\xef\xbb\xbf"), "the disk's BOM");
                let lines = String::from_utf8(bytes).expect("UTF-8");
                assert_eq!(lines.matches('\n').count(), lines.matches("\r\n").count());
            } else {
                assert_eq!(f.disk(&path), saved, "{name}");
            }
        }
    }

    #[test]
    fn a_merge_keeps_the_chosen_line_ending_even_when_it_matched_the_base() {
        let f = Fixture::new("merge-chosen-eol");
        for (name, ending, base, disk, merged) in [
            (
                "CRLF",
                Eol::CrLf,
                "a\r\nb\r\nc\r\nd\n",
                "changed\nb\r\nc\r\nd\n",
                "changed\r\nb\r\nc\r\nd\r\n",
            ),
            (
                "LF",
                Eol::Lf,
                "a\nb\nc\nd\r\n",
                "changed\r\nb\nc\nd\r\n",
                "changed\nb\nc\nd\n",
            ),
        ] {
            let file = format!("{name}.txt");
            let path = f.write(&file, base.as_bytes());
            let b = f.find_settled(&path);
            f.run(set_encoding(&f.core, b, name, &CancelToken::detached()))
                .expect("converted");
            f.write(&file, disk.as_bytes());
            f.inject(&path, ChangeKind::Modified);
            f.until("the conflict", |f| f.conflict(b).is_some());
            f.resolve(b, Resolution::Merge).expect("merged");
            assert_eq!(f.read(|ed| ed.buffers.get(b).expect("buffer").meta().eol), ending);
            assert_eq!(f.text(b), merged);
            f.save(b).expect("saved");
            assert_eq!(f.disk(&path), merged.as_bytes());
        }
    }

    #[test]
    fn keeping_the_buffer_keeps_its_own_treatment_of_lone_lfs() {
        let f = Fixture::new("keep-line-ends");
        let mixed = "a\r\nb\r\nc\r\nd\n";
        let pure = "a\r\nb\r\nc\r\nd\r\n";
        for (name, original, other, prefix, written) in [
            ("mixed.txt", mixed, pure, "x", "x"),
            ("pure.txt", pure, mixed, "pasted\n", "pasted\r\n"),
        ] {
            let path = f.write(name, original.as_bytes());
            let b = f.find_settled(&path);
            f.insert(b, 0, prefix);
            f.write(name, other.as_bytes());
            f.inject(&path, ChangeKind::Modified);
            f.until("the conflict", |f| f.conflict(b).is_some());
            f.resolve(b, Resolution::KeepBuffer).expect("kept");
            f.save(b).expect("saved");
            assert_eq!(f.disk(&path), format!("{written}{original}").as_bytes(), "{name}");
        }

        let path = f.write("take.txt", pure.as_bytes());
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine");
        f.write("take.txt", mixed.as_bytes());
        f.inject(&path, ChangeKind::Modified);
        f.until("the conflict", |f| f.conflict(b).is_some());
        f.resolve(b, Resolution::TakeDisk).expect("taken");
        f.insert(b, 0, "x");
        f.save(b).expect("saved");
        assert_eq!(f.disk(&path), format!("x{mixed}").as_bytes());
    }

    #[test]
    fn a_conflict_goes_when_the_file_goes_back_to_its_base() {
        let f = Fixture::new("back-to-base");
        let path = f.write("hello.py", b"print('hello')\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "# mine\n");
        f.write("hello.py", b"print('disk')\n");
        f.inject(&path, ChangeKind::Modified);
        f.until("the conflict", |f| f.conflict(b).is_some());
        f.write("hello.py", b"print('hello')\n");
        f.inject(&path, ChangeKind::Modified);
        f.until("the banner to go", |f| f.conflict(b).is_none());
        assert!(
            f.modified(b),
            "the edits are ordinary modifications against the file"
        );
        assert_eq!(f.text(b), "# mine\nprint('hello')\n");
        // Without a watch report, the banner's key must check the disk first.
        f.write("hello.py", b"print('disk')\n");
        f.inject(&path, ChangeKind::Modified);
        f.until("the conflict", |f| f.conflict(b).is_some());
        f.write("hello.py", b"print('hello')\n");
        let refused = f.resolve(b, Resolution::TakeDisk).expect_err("nothing to take");
        assert!(refused.to_string().contains("has not changed"), "{refused}");
        assert_eq!(f.text(b), "# mine\nprint('hello')\n", "no stale text is taken");
        assert!(f.conflict(b).is_none());
        f.save(b).expect("saved");
        assert_eq!(f.disk(&path), b"# mine\nprint('hello')\n");
    }

    #[test]
    fn a_changed_write_only_file_stays_unverified_on_retry() {
        if !ned_platform::test_tools::unix_only("A writable file without read permission uses Unix modes") {
            return;
        }
        let f = Fixture::new("unverified");
        let path = f.write("s.txt", b"base\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        f.write("s.txt", b"other writer\n");
        ned_platform::test_tools::set_mode(&path, 0o200).expect("write-only");
        assert!(
            f.save(b)
                .expect_err("comparison failed")
                .to_string()
                .contains("could not be read")
        );
        assert!(f.modified(b));
        ned_platform::test_tools::set_mode(&path, 0o600).expect("inspect the file after the warning");
        assert_eq!(f.disk(&path), b"other writer\n");
        ned_platform::test_tools::set_mode(&path, 0o200).expect("restore the original permissions");
        assert!(f.save(b).is_err());
        ned_platform::test_tools::set_mode(&path, 0o600).expect("readable");
        assert_eq!(f.disk(&path), b"other writer\n");
        assert!(f.modified(b));
    }

    #[test]
    fn a_writer_after_the_snapshot_stops_an_ordinary_save() {
        let f = Fixture::new("save-snapshot");
        let path = f.write("notes.txt", b"first\n");
        let b = f.find(&path);
        f.insert(b, 0, "mine ");
        f.run(async {
            let token = CancelToken::detached();
            let mut saving = std::pin::pin!(save(&f.core, b, &token));
            f.encode_save(saving.as_mut()).await;
            f.write("notes.txt", b"another writer\n");
            assert!(saving.await.is_err());
        });
        assert_eq!(f.disk(&path), b"another writer\n");
        assert!(f.modified(b));
        assert!(f.banner_shows(b));
        f.resolve(b, Resolution::KeepBuffer).expect("kept");
        assert_eq!(f.save(b).expect("save after keeping"), Saved::Written);
        assert_eq!(f.disk(&path), b"mine first\n");
        assert!(!f.modified(b));
        assert!(!f.banner_shows(b));
    }

    #[test]
    fn a_draft_sees_a_file_created_with_an_equivalent_spelling() {
        if !ned_platform::RUNNING_ON_MACOS {
            return;
        }
        let f = Fixture::new("draft-spelling");
        for (typed, created) in [("notes.txt", "Notes.txt"), ("café.txt", "cafe\u{301}.txt")] {
            let path = f.path(typed);
            let b = f.find_settled(&path);
            f.insert(b, 0, "mine\n");
            let other = f.write(created, b"theirs\n");
            f.inject(&other, ChangeKind::Created);
            if !path.exists() {
                // This volume distinguishes the names.
                f.settle();
                assert!(f.conflict(b).is_none());
                continue;
            }
            f.until("a draft conflict", |f| f.conflict(b).is_some());
            assert_eq!(f.text(b), "mine\n");
            let real = ned_platform::path::canonical(&other).expect("the file exists");
            assert_eq!(f.read(|ed| ed.buffers.visiting(&real)), Some(b));
        }
    }

    #[test]
    fn a_file_created_during_the_checks_of_a_new_file_is_kept() {
        let f = Fixture::new("save-created-meanwhile");
        let path = f.path("notes.txt");
        let b = f.find(&path);
        f.insert(b, 0, "mine\n");
        f.run(async {
            let cancel = CancelToken::detached();
            let mut saving = std::pin::pin!(save(&f.core, b, &cancel));
            f.io_step(saving.as_mut()).await; // before the hooks: no file
            f.io_step(saving.as_mut()).await; // write protection
            // The new file matches the buffer's empty base.
            f.write("notes.txt", b"");
            let refused = saving.await.expect_err("refused");
            assert!(refused.to_string().contains("changed on disk"), "{refused}");
        });
        assert_eq!(f.disk(&path), b"");
        assert!(f.modified(b));
        assert_eq!(f.save(b).expect("the file is still empty"), Saved::Written);
        assert_eq!(f.disk(&path), b"mine\n");
    }

    fn save_waiting_for_the_turn(
        name: &str,
        meanwhile: impl FnOnce(&Fixture, &Path, BufferId),
    ) -> (Fixture, PathBuf, BufferId, Result<Saved, CmdError>) {
        let f = Fixture::new(name);
        let path = f.write("notes.txt", b"first\n");
        let b = f.find(&path);
        f.insert(b, 0, "mine ");
        let saved = f.run(async {
            let cancel = CancelToken::detached();
            let stat = f.core.services().vfs.stat(&path).await.expect("the file");
            let other = f.path("other.txt");
            let paths = [(other.as_path(), None), (path.as_path(), Some(&stat))];
            let turns = write_turns(&f.core, paths, &cancel).await.expect("the turns");
            let mut saving = std::pin::pin!(save(&f.core, b, &cancel));
            f.encode_save(saving.as_mut()).await;
            assert!(futures_util::poll!(&mut saving).is_pending()); // at the turn
            meanwhile(&f, &path, b);
            drop(turns);
            saving.await
        });
        (f, path, b, saved)
    }

    #[test]
    fn a_save_waiting_for_its_turn_cannot_write_after_exit_was_decided() {
        let (f, path, b, saved) = save_waiting_for_the_turn("save-turn-exit", |f, _, b| {
            f.undo();
            assert!(!f.modified(b));
            assert!(!f.read(save::writing), "the save still waits for its turn");
            f.core
                .update(ned_core::server::decide_end)
                .expect("the editor is free");
        });
        assert!(matches!(saved, Err(CmdError::Cancelled)), "{saved:?}");
        assert_eq!(f.disk(&path), b"first\n");
        assert_eq!(f.text(b), "first\n");
    }

    #[test]
    fn a_save_that_waited_for_its_file_s_rename_never_brings_the_old_name_back() {
        let (f, path, b, saved) = save_waiting_for_the_turn("save-turn-renamed", |f, path, b| {
            let to = f.path("new.txt");
            std::fs::rename(path, &to).expect("renamed");
            f.core
                .update(|cx| visit::renamed(cx, b, to))
                .expect("the editor is free");
        });
        assert!(saved.is_err());
        assert!(!path.exists());
        let to = f.path("new.txt");
        assert_eq!(f.disk(&to), b"first\n");
        assert_eq!(f.save(b).expect("the next save"), Saved::Written);
        assert_eq!(f.disk(&to), b"mine first\n");
    }

    #[test]
    fn a_link_to_no_file_follows_its_file_through_linked_folders_and_chains() {
        let f = Fixture::new("link-chain");
        std::fs::create_dir_all(f.path("repo/sub")).expect("a repository");
        std::fs::create_dir_all(f.path("home")).expect("a home");
        // `home/jump/..` is `repo`, not `home`.
        if !ned_platform::test_tools::symlink_or_skip(Path::new("../repo/sub"), f.path("home/jump")) {
            return;
        }
        let through = f.path("home/rc");
        assert!(ned_platform::test_tools::symlink_or_skip(
            Path::new("jump/../rc"),
            &through
        ));
        let chain = f.path("home/chain");
        assert!(ned_platform::test_tools::symlink_or_skip(
            Path::new("mid"),
            &chain
        ));
        assert!(ned_platform::test_tools::symlink_or_skip(
            Path::new("../repo/chained"),
            f.path("home/mid")
        ));
        // Windows reads `..` in a path by its text, so the linked folder's case is a Unix one.
        let cases = [(&chain, "repo/chained"), (&through, "repo/rc")];
        for (link, file) in &cases[..if ned_platform::RUNNING_ON_WINDOWS { 1 } else { 2 }] {
            let b = f.find_settled(link);
            assert_eq!(f.text(b), "", "a new file");
            let real = ned_platform::path::canonical(&f.write(file, b"theirs\n")).expect("the file");
            f.until(file, |f| {
                f.inject(&real, ChangeKind::Created);
                f.text(b) == "theirs\n"
            });
        }
    }

    #[test]
    fn a_linked_file_follows_changes_through_its_target_and_its_link() {
        let f = Fixture::new("link-watch");
        std::fs::create_dir_all(f.path("repo")).expect("a repository");
        std::fs::create_dir_all(f.path("home")).expect("a home");
        f.write("repo/rc", b"one\n");
        f.write("repo/rc.new", b"other\n");
        let link = f.path("home/rc");
        if !ned_platform::test_tools::symlink_or_skip(Path::new("../repo/rc"), &link) {
            return;
        }
        let b = f.find_settled(&link);
        let real = |f: &Fixture| {
            f.read(|ed| ed.buffers.get(b).and_then(|b| b.file.as_ref()?.canonical.clone()))
                .expect("the visit resolved the link")
        };
        f.write("repo/rc", b"two\n");
        f.inject(&real(&f), ChangeKind::Modified);
        f.until("the change through the target", |f| f.text(b) == "two\n");
        // Retargeting the link must move the target's watch.
        std::fs::remove_file(&link).expect("the old link goes");
        assert!(ned_platform::test_tools::symlink_or_skip(
            Path::new("../repo/rc.new"),
            &link
        ));
        f.inject(&link, ChangeKind::Created);
        f.until("the new target's text", |f| f.text(b) == "other\n");
        let moved = real(&f);
        assert!(moved.ends_with("rc.new"), "{}", moved.display());
        f.write("repo/rc.new", b"three\n");
        f.inject(&moved, ChangeKind::Modified);
        f.until("the change through the new target", |f| f.text(b) == "three\n");
        // Watch the new target even while it is missing.
        std::fs::remove_file(&link).expect("the link goes");
        assert!(ned_platform::test_tools::symlink_or_skip(
            Path::new("../repo/rc.later"),
            &link
        ));
        f.inject(&link, ChangeKind::Created);
        f.until("the old file no longer the link's", |f| {
            f.read(|ed| {
                ed.buffers
                    .get(b)
                    .is_some_and(|b| b.file.as_ref().is_some_and(|file| file.canonical.is_none()))
            })
        });
        let later = f.write("repo/rc.later", b"four\n");
        let later = ned_platform::path::canonical(&later).expect("the new file");
        f.until("the file the link names now", |f| {
            f.inject(&later, ChangeKind::Created);
            f.text(b) == "four\n"
        });
    }

    #[test]
    fn save_as_keeps_the_only_copy_before_and_after_a_deletion_report() {
        let f = Fixture::new("save-as-deleted");
        let path = f.write("lost.txt", b"only copy\n");
        let owner = f.find_settled(&path);
        let source = f.find(&f.write("source.txt", b"other\n"));
        std::fs::remove_file(&path).expect("removed");
        for reported in [false, true] {
            if reported {
                f.run(sync::check(&f.core, owner)).expect("deletion check");
            }
            f.run(f.save_as(source, &path)).expect_err("in use");
            assert!(!path.exists());
            assert_eq!(f.text(owner), "only copy\n");
            assert_eq!(f.read(|ed| ed.buffers.visiting(&path)), Some(owner));
        }
    }

    #[test]
    fn save_as_cannot_take_the_name_of_an_edited_draft() {
        let f = Fixture::new("save-as-draft");
        let path = f.path("draft.txt");
        let draft = f.find(&path);
        f.insert(draft, 0, "keep me");
        let source = f.find(&f.write("source.txt", b"other\n"));
        f.run(f.save_as(source, &path)).expect_err("in use");
        let link = f.path("alias.txt");
        if ned_platform::test_tools::symlink_or_skip("draft.txt", &link) {
            f.run(f.save_as(source, &link)).expect_err("target in use");
        }
        assert!(!path.exists());
        assert_eq!(f.text(draft), "keep me");
        assert_eq!(f.read(|ed| ed.buffers.visiting(&path)), Some(draft));
    }

    #[test]
    fn save_as_onto_a_dangling_link_creates_the_file_it_names() {
        let f = Fixture::new("save-as-dangling");
        let link = f.path("notes.txt");
        if !ned_platform::test_tools::symlink_or_skip(Path::new("repo").join("notes.txt"), &link) {
            return;
        }
        let b = f.find(&f.write("draft.txt", b"mine\n"));
        // The target is missing, so saving must succeed without an overwrite prompt.
        assert_eq!(f.run(f.save_as(b, &link)).expect("saved"), Saved::Written);
        let target = f.path("repo/notes.txt");
        assert_eq!(f.disk(&target), b"mine\n");
        let entry = std::fs::symlink_metadata(&link).expect("the link");
        assert!(entry.file_type().is_symlink(), "the link stays a link");
        let real = ned_platform::path::canonical(&target).ok();
        f.read(|ed| {
            let file = ed.buffers.get(b).expect("buffer").file.as_ref().expect("a file");
            assert_eq!(file.path, link);
            assert_eq!(file.canonical, real, "the buffer knows the file it holds");
        });
        assert!(!f.modified(b));
        assert_eq!(f.find(&target), b, "the file's own name finds its buffer");
    }

    #[test]
    fn save_as_onto_a_link_to_a_file_asks() {
        let f = Fixture::new("save-as-link");
        let target = f.write("target.txt", b"theirs\n");
        let link = f.path("link.txt");
        if !ned_platform::test_tools::symlink_or_skip("target.txt", &link) {
            return;
        }
        let b = f.find(&f.write("draft.txt", b"mine\n"));
        f.run(async {
            tokio::select! {
                saved = f.save_as(b, &link) => panic!("saved without a question: {saved:?}"),
                () = f.wait_for_question() => {}
            }
        });
        assert_eq!(f.disk(&target), b"theirs\n");
    }

    type Act = Box<dyn FnOnce() -> std::io::Result<()> + Send>;

    /// A local file system on which another program acts between a save's last check and its write.
    struct AtSave {
        inner: Arc<dyn Vfs>,
        fail_reads: Arc<std::sync::OnceLock<PathBuf>>,
        act: Arc<std::sync::Mutex<Option<Act>>>,
        hold: Option<Arc<(Notify, Notify)>>,
    }

    impl Vfs for AtSave {
        fn read(&self, p: &Path) -> BoxFuture<'_, std::io::Result<Bytes>> {
            if self.fail_reads.get().is_some_and(|path| path == p) {
                return Box::pin(std::future::ready(Err(std::io::Error::other("read failed"))));
            }
            self.inner.read(p)
        }
        fn stat(&self, p: &Path) -> BoxFuture<'_, std::io::Result<Stat>> {
            self.inner.stat(p)
        }
        fn lstat(&self, p: &Path) -> BoxFuture<'_, std::io::Result<Stat>> {
            self.inner.lstat(p)
        }
        fn canonicalize(&self, p: &Path) -> BoxFuture<'_, std::io::Result<PathBuf>> {
            self.inner.canonicalize(p)
        }
        fn list_dir(&self, p: &Path) -> BoxFuture<'_, std::io::Result<Vec<DirEntry>>> {
            self.inner.list_dir(p)
        }
        fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, std::io::Result<()>> {
            self.inner.create_dir_all(p)
        }
        fn save(
            &self,
            name: &Path,
            data: Bytes,
            request: &SaveRequest,
        ) -> BoxFuture<'_, std::io::Result<SavedFile>> {
            if let Some(act) = self.act.lock().expect("not poisoned").take()
                && let Err(err) = act()
            {
                return Box::pin(std::future::ready(Err(err)));
            }
            let save = self.inner.save(name, data, request);
            let hold = self.hold.clone();
            Box::pin(async move {
                let saved = save.await;
                if let Some(hold) = hold {
                    hold.0.notify_one();
                    hold.1.notified().await;
                }
                saved
            })
        }
    }

    /// A save signals the first notification after writing and waits for the second.
    fn holding_saves(name: &str) -> (Fixture, Arc<(Notify, Notify)>) {
        let hold = Arc::new((Notify::new(), Notify::new()));
        let held = Some(Arc::clone(&hold));
        let f = Fixture::with_vfs(name, |inner| {
            Arc::new(AtSave {
                inner,
                fail_reads: Arc::default(),
                act: Arc::default(),
                hold: held,
            })
        });
        (f, hold)
    }

    fn at_save(name: &str) -> (Fixture, impl Fn(Act)) {
        let act = Arc::new(std::sync::Mutex::new(None));
        let next = Arc::clone(&act);
        let f = Fixture::with_vfs(name, |inner| {
            Arc::new(AtSave {
                inner,
                fail_reads: Arc::default(),
                act,
                hold: None,
            })
        });
        (f, move |act| *next.lock().expect("not poisoned") = Some(act))
    }

    #[test]
    fn typing_during_the_permission_check_stays_out_of_the_cleaned_snapshot() {
        let f = Fixture::new("save-check-typing");
        let path = f.write("source.txt", b"note  \n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "my ");
        f.pre_save(Scope::Buffer(b), |cx, b| {
            let ed = cx.editor();
            ed.flush(b);
            let buf = ed.buffers.get(b).unwrap();
            let change =
                ned_text::PreparedChange::from_text(buf.text(), buf.version(), Text::from("my note\n"));
            save::stage_cleanup(cx, b, change).unwrap();
        });
        f.run(async {
            let cancel = CancelToken::detached();
            let mut saving = std::pin::pin!(save(&f.core, b, &cancel));
            f.io_step(saving.as_mut()).await;
            let check = f.hold_io();
            assert!(futures_util::poll!(&mut saving).is_pending());
            f.insert(b, 0, "later ");
            check.await;
            saving.await.expect("saved");
        });
        assert_eq!(f.disk(&path), b"my note\n");
        assert_eq!(f.text(b), "later my note  \n");
        assert!(f.modified(b));
        f.undo();
        assert!(f.modified(b), "the untrimmed snapshot was never saved");
    }

    #[test]
    fn save_as_publishes_hook_edits_only_after_the_write_succeeds() {
        let (f, at_next_save) = at_save("save-as-hook");
        let source = f.write("source.md", b"original\n");
        let target = f.path("copy.txt");
        let b = f.find_settled(&source);
        f.insert(b, 0, "my ");
        f.pre_save(Scope::Buffer(b), |cx, working| {
            cx.edit(working)
                .expect("writable")
                .insert(0, "hook ")
                .expect("insert");
        });
        at_next_save(Box::new(|| Err(std::io::ErrorKind::WriteZero.into())));
        f.run(f.save_as(b, &target)).expect_err("failed write");
        assert_eq!(f.text(b), "my original\n");
        assert_eq!(f.read(|ed| ed.buffers.visiting(&source)), Some(b));
        f.undo();
        assert_eq!(f.text(b), "original\n");
        f.run(f.save_as(b, &target)).expect("saved");
        assert_eq!(f.disk(&target), b"hook original\n");
        assert_eq!(f.text(b), "hook original\n");
        assert!(!f.modified(b));
    }

    #[test]
    fn typing_while_a_save_as_hook_runs_keeps_the_copy_and_the_newer_edits() {
        let f = Fixture::new("save-as-hook-typing");
        let source = f.write("source.txt", b"original\n");
        let b = f.find_settled(&source);
        let target = f.path("copy.txt");
        f.pre_save(Scope::Buffer(b), move |cx, working| {
            assert_ne!(working, b);
            cx.edit(working)
                .expect("copy")
                .insert(0, "hook ")
                .expect("hook edit");
            cx.edit(b).expect("source").insert(0, "later ").expect("typed");
        });
        f.run(f.save_as(b, &target)).expect("saved");
        assert_eq!(f.disk(&source), b"original\n");
        assert_eq!(f.disk(&target), b"hook original\n");
        assert_eq!(f.read(|ed| ed.buffers.visiting(&target)), Some(b));
        assert_eq!(f.text(b), "later original\n");
        assert!(f.modified(b));
    }

    #[test]
    fn reloading_a_staged_source_stops_save_as_before_writing() {
        let f = Fixture::new("save-as-reload");
        let source = f.write("source.txt", b"original\n");
        let b = f.find_settled(&source);
        let target = f.path("copy.txt");
        let file = source.clone();
        f.pre_save_task(move |core, stage, _| {
            assert_ne!(stage, b);
            std::fs::write(&file, b"reloaded from disk\n").expect("external edit");
            Box::pin(async move {
                assert_eq!(
                    sync::check(&core, b).await.expect("check"),
                    sync::Checked::Reloaded
                );
                Ok(Value::Nil)
            })
        });
        f.run(f.save_as(b, &target))
            .expect_err("the staged copy predates the reload");
        assert!(!target.exists());
        assert_eq!(f.read(|ed| ed.buffers.visiting(&source)), Some(b));
        assert_eq!(f.text(b), "reloaded from disk\n");
        assert!(!f.modified(b));
    }

    #[test]
    fn a_save_queued_behind_a_declined_save_as_never_writes_the_original() {
        let f = Fixture::new("save-as-refused");
        let source = f.write("source.txt", b"original\n");
        let target = f.write("copy.txt", b"other\n");
        let b = f.find_settled(&source);
        f.insert(b, 0, "draft ");
        f.run(async {
            let mut first = std::pin::pin!(f.save_as(b, &target));
            tokio::select! {
                ended = &mut first => panic!("expected a question: {ended:?}"),
                () = f.wait_for_question() => {}
            }
            let cancel = CancelToken::detached();
            let mut second = std::pin::pin!(save(&f.core, b, &cancel));
            assert!(futures_util::poll!(&mut second).is_pending());
            f.answer(false);
            first.await.expect_err("declined");
            let why = second.await.expect_err("no fallback").to_string();
            assert!(why.contains("Save As did not finish"), "{why}");
        });
        assert_eq!(f.disk(&source), b"original\n");
        assert_eq!(f.disk(&target), b"other\n");
        assert!(f.modified(b));
        f.save(b).expect("a fresh save");
        assert_eq!(f.disk(&source), b"draft original\n");
    }

    #[test]
    fn a_save_follows_the_last_queued_save_as_outcome() {
        for accept_last in [false, true] {
            let f = Fixture::new("save-as-queue");
            let source = f.write("source.txt", b"original\n");
            let first = f.write("first.txt", b"first\n");
            let last = f.write("last.txt", b"last\n");
            let b = f.find_settled(&source);
            f.pre_save(Scope::Buffer(b), move |cx, working| {
                if working != b {
                    cx.edit(b).expect("source").insert(0, "later ").expect("typed");
                }
            });
            f.run(async {
                let mut one = std::pin::pin!(f.save_as(b, &first));
                tokio::select! {
                    ended = &mut one => panic!("expected the first question: {ended:?}"),
                    () = f.wait_for_question() => {}
                }
                let mut two = std::pin::pin!(f.save_as(b, &last));
                assert!(futures_util::poll!(&mut two).is_pending());
                let cancel = CancelToken::detached();
                let mut plain = std::pin::pin!(save(&f.core, b, &cancel));
                assert!(futures_util::poll!(&mut plain).is_pending());
                f.answer(!accept_last);
                assert_eq!(one.await.is_ok(), !accept_last);
                tokio::select! {
                    ended = &mut two => panic!("expected the second question: {ended:?}"),
                    () = f.wait_for_question() => {}
                }
                f.answer(accept_last);
                assert_eq!(two.await.is_ok(), accept_last);
                if accept_last {
                    assert_eq!(plain.await.expect("follow the last copy"), Saved::Written);
                } else {
                    let why = plain.await.expect_err("no fallback").to_string();
                    assert!(
                        why.contains("first.txt") && why.contains("Save As did not finish"),
                        "{why}"
                    );
                }
            });
            assert_eq!(f.disk(&source), b"original\n");
            if accept_last {
                assert_eq!(f.disk(&first), b"first\n");
                assert_eq!(f.disk(&last), b"later original\n");
            } else {
                assert_eq!(f.disk(&first), b"original\n");
                assert_eq!(f.disk(&last), b"last\n");
            }
            assert_eq!(f.modified(b), !accept_last);
        }
    }

    #[test]
    fn recreating_a_deleted_file_keeps_its_contents_private() {
        use ned_platform::test_tools::{mode, set_mode, unix_only};

        if !unix_only("Unix file modes") {
            return;
        }

        let f = Fixture::new("save-deleted-mode");
        let path = f.write("private.txt", b"original\n");
        set_mode(&path, 0o600).expect("private file");
        let b = f.find_settled(&path);
        f.insert(b, 0, "edited ");
        std::fs::remove_file(&path).expect("deleted");
        f.run(sync::check(&f.core, b)).expect("deletion check");

        f.save(b).expect("recreated");
        assert_eq!(f.disk(&path), b"edited original\n");
        assert_eq!(mode(&path).expect("mode"), Some(0o600));
    }

    #[test]
    fn save_as_limits_new_file_permissions_and_releases_a_permissions_lock() {
        use ned_platform::test_tools::{mode, set_mode, unix_only};
        if !unix_only("Unix file modes") {
            return;
        }
        let f = Fixture::new("save-as-mode");
        for (name, bits) in [("private", 0o600), ("protected", 0o400)] {
            let path = f.write(name, b"text\n");
            set_mode(&path, bits).expect("source permissions");
            let b = f.find_settled(&path);
            let copy = f.path(&format!("{name}.txt"));
            f.run(f.save_as(b, &copy)).expect("copy");
            assert_eq!(mode(&copy).expect("mode"), Some(0o600));
            f.insert(b, 0, "more ");
            assert_eq!(f.text(b), "more text\n");
        }
    }

    #[test]
    fn typing_during_save_as_keeps_the_source_edits_unsaved() {
        let (f, hold) = holding_saves("save-as-typing");
        let b = f.find_settled(&f.write("source.txt", b"original\n"));
        let to = f.path("copy.txt");
        f.pre_save(Scope::Buffer(b), |cx, working| {
            cx.edit(working)
                .expect("writable")
                .insert(0, "hook ")
                .expect("insert");
        });
        f.run(async {
            let mut saving = std::pin::pin!(f.save_as(b, &to));
            tokio::select! {
                ended = &mut saving => panic!("the write is held: {ended:?}"),
                () = hold.0.notified() => {}
            }
            assert_eq!(f.text(b), "original\n");
            f.insert(b, 0, "later ");
            hold.1.notify_one();
            saving.await.expect("saved");
        });
        assert_eq!(f.disk(&to), b"hook original\n");
        assert_eq!(f.text(b), "later original\n");
        assert!(f.modified(b));
    }

    #[test]
    fn a_file_made_at_the_last_moment_is_kept() {
        let (f, at_next_save) = at_save("save-late-creator");
        let target = f.path("target.txt");
        let theirs = |path: &Path| {
            let path = path.to_owned();
            at_next_save(Box::new(move || std::fs::write(path, "another writer\n")));
        };
        let draft = f.find(&f.write("draft.txt", b"mine\n"));
        let mut names = vec![target.clone()];
        let link = f.path("link.txt");
        if ned_platform::test_tools::symlink_or_skip("target.txt", &link) {
            names.push(link.clone());
        }
        for name in &names {
            theirs(&target);
            let refused = f.run(f.save_as(draft, name)).expect_err("refused").to_string();
            assert!(
                refused.ends_with(" changed on disk; choose the destination again"),
                "{refused}"
            );
            assert_eq!(f.disk(&target), b"another writer\n");
            assert_eq!(
                f.read(|ed| ed.buffers.visiting(name)),
                None,
                "nothing is bound to it"
            );
            std::fs::remove_file(&target).expect("removed");
        }
        for name in names {
            let b = f.find(&name);
            f.insert(b, 0, "mine\n");
            theirs(&target);
            f.save(b).expect_err("changed on disk");
            assert_eq!(f.disk(&target), b"another writer\n");
            assert!(f.modified(b));
            assert!(f.banner_shows(b));
            f.resolve(b, Resolution::KeepBuffer).expect("kept");
            assert_eq!(f.save(b).expect("save after keeping"), Saved::Written);
            assert_eq!(f.disk(&target), b"mine\n");
            assert!(!f.banner_shows(b));
            f.core.update(|cx| cx.editor().kill_buffer(b)).expect("free");
            std::fs::remove_file(&target).expect("removed");
        }
    }

    #[test]
    fn a_file_replaced_or_removed_at_the_last_moment_is_not_written() {
        use ned_core::files::save::{SaveGuard, save_guarded};

        let (f, at_next_save) = at_save("save-late-replacement");
        let path = f.write("notes.txt", b"first\n");
        let b = f.find(&path);
        f.insert(b, 0, "mine ");
        let fresh = f.write("fresh.txt", b"another writer\n");
        let to = path.clone();
        at_next_save(Box::new(move || std::fs::rename(fresh, to)));
        assert!(f.save(b).is_err());
        assert_eq!(f.disk(&path), b"another writer\n");
        assert!(f.banner_shows(b));
        f.resolve(b, Resolution::KeepBuffer).expect("kept");
        assert_eq!(f.save(b).expect("save after keeping"), Saved::Written);
        assert_eq!(f.disk(&path), b"mine first\n");

        f.insert(b, 0, "more ");
        let gone = path.clone();
        at_next_save(Box::new(move || std::fs::remove_file(gone)));
        let mut guard = SaveGuard {
            path: &path,
            version: f.read(|ed| ed.buffers.get(b).expect("buffer").version()),
            form: None,
            existed: Some(true),
        };
        let cancel = CancelToken::detached();
        assert!(f.run(save_guarded(&f.core, b, &cancel, &mut guard)).is_err());
        assert!(!path.exists(), "a file that is gone is not made again");
        assert!(f.modified(b));
    }

    #[test]
    fn a_link_a_hook_changes_is_followed_to_its_new_file() {
        let f = Fixture::new("save-hook-retargets");
        let link = f.path("link.txt");
        if !ned_platform::test_tools::symlink_or_skip("a.txt", &link) {
            return;
        }
        let b = f.find(&link);
        f.insert(b, 0, "mine\n");
        let changed = link.clone();
        f.before_saving(move || {
            if std::fs::remove_file(&changed).is_ok() {
                ned_platform::test_tools::symlink("b.txt", &changed).expect("a link");
            }
        });
        assert_eq!(f.save(b).expect("saved"), Saved::Written);
        assert_eq!(f.disk(&f.path("b.txt")), b"mine\n");
        assert!(!f.path("a.txt").exists());
        assert!(!f.modified(b));
    }

    /// Simulate a link retargeted after the file system followed it.
    #[test]
    fn a_save_that_lost_its_name_says_where_the_text_is() {
        use ned_platform::fs::atomic::Astray;

        let (f, at_next_save) = at_save("save-astray");
        let path = f.write("notes.txt", b"first\n");
        let b = f.find(&path);
        f.insert(b, 0, "mine ");
        let astray = Astray::new(&path, Some(f.path("elsewhere.txt")), false);
        at_next_save(Box::new(move || Err(std::io::Error::other(astray))));
        let error = f.save(b).expect_err("failed").to_string();
        assert!(
            error.contains(visit::shown(&f.path("elsewhere.txt")).as_ref()),
            "{error}"
        );
        assert!(f.modified(b), "the buffer keeps the text");
        assert!(!f.banner_shows(b));
        assert_eq!(f.save(b).expect("the next save"), Saved::Written);
    }

    #[test]
    fn a_save_through_a_moved_link_leaves_the_first_file_to_its_own_buffer() {
        let f = Fixture::new("save-moved-link");
        let (first, second) = (f.write("a.txt", b"a\n"), f.write("b.txt", b"b\n"));
        let link = f.path("link.txt");
        if !ned_platform::test_tools::symlink_or_skip("a.txt", &link) {
            return;
        }
        let b = f.find_settled(&link);
        std::fs::remove_file(&link).expect("removed");
        ned_platform::test_tools::symlink("b.txt", &link).expect("a link");
        f.insert(b, 0, "mine ");
        assert!(
            f.save(b).is_err(),
            "the link leads to a file the buffer never read"
        );
        f.resolve(b, Resolution::KeepBuffer).expect("kept");
        assert_eq!(f.save(b).expect("save after keeping"), Saved::Written);
        assert_eq!(f.disk(&second), b"mine a\n");
        assert_eq!(f.disk(&first), b"a\n");
        let opened = f.find_settled(&first);
        assert_ne!(opened, b);
        assert_eq!(f.text(opened), "a\n");
        assert_eq!(f.find(&second), b, "the file it was saved to is the buffer's");
    }

    #[test]
    fn a_file_renamed_during_its_save_keeps_its_new_name() {
        let (f, hold) = holding_saves("save-renamed");
        let (old, new) = (f.write("old.txt", b"first\n"), f.path("new.txt"));
        let b = f.find(&old);
        f.insert(b, 0, "mine ");
        f.run(async {
            let cancel = CancelToken::detached();
            let mut saving = std::pin::pin!(save(&f.core, b, &cancel));
            tokio::select! {
                ended = &mut saving => panic!("the write is held: {ended:?}"),
                () = hold.0.notified() => {}
            }
            std::fs::rename(&old, &new).expect("renamed");
            f.core
                .update(|cx| visit::renamed(cx, b, new.clone()))
                .expect("free");
            hold.1.notify_one();
            saving.await.expect("saved");
        });
        assert_eq!(f.disk(&new), b"mine first\n");
        f.write("old.txt", b"another file\n");
        let opened = f.find_settled(&old);
        assert_ne!(opened, b, "the old name is another file's now");
        assert_eq!(f.text(opened), "another file\n");
        assert_eq!(f.find(&new), b);
    }

    #[test]
    fn a_move_holds_the_file_and_the_name_it_leaves_empty() {
        let f = Fixture::new("move-turns");
        let path = f.write("notes.txt", b"one\n");
        let twin = f.path("twin.txt");
        std::fs::hard_link(&path, &twin).expect("a hard link");
        f.run(async {
            let cancel = CancelToken::detached();
            let vfs = &f.core.services().vfs;
            let stat = vfs.stat(&path).await.expect("file");
            let alias = vfs.stat(&twin).await.expect("alias");
            let entry = (path.as_path(), Some(&stat));
            let held = write_turns(&f.core, [entry, entry], &cancel).await.expect("free");
            let mut by_id = std::pin::pin!(write_turn(&f.core, &twin, Some(&alias), &cancel));
            let mut by_name = std::pin::pin!(write_turn(&f.core, &path, None, &cancel));
            assert!(futures_util::poll!(&mut by_id).is_pending());
            assert!(futures_util::poll!(&mut by_name).is_pending());
            drop(held);
            by_id.await.expect("the file is free");
            by_name.await.expect("the name is free");
        });
    }

    #[test]
    fn a_dropped_save_ends_only_when_its_write_did() {
        let (f, hold) = holding_saves("save-dropped");
        let path = f.write("notes.txt", b"first\n");
        std::fs::hard_link(&path, f.path("twin.txt")).expect("a hard link");
        let b = f.find(&path);
        f.insert(b, 0, "mine ");
        f.run(async {
            let cancel = CancelToken::detached();
            {
                let mut saving = std::pin::pin!(save(&f.core, b, &cancel));
                tokio::select! {
                    ended = &mut saving => panic!("the write is held: {ended:?}"),
                    () = hold.0.notified() => {}
                }
            }
            assert_eq!(f.disk(&path), b"mine first\n", "written, not yet answered");
            assert!(f.read(save::writing));
            assert!(f.read(|ed| {
                marks::marks(ed, ed.buffers.get(b).expect("buffer")).contains(&FileMark::Busy)
            }));
            // The watch reports the write meanwhile: the check waits for the save's end.
            f.inject(&path, ChangeKind::Modified);
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert!(f.modified(b));
            assert!(
                f.conflict(b).is_none(),
                "no conflict is read into ned's own write"
            );
            // Shutdown must still wait for the write after the save command is dropped.
            let mut leaving = std::pin::pin!(save::writes_ended(&f.core));
            assert!(futures_util::poll!(&mut leaving).is_pending());
            hold.1.notify_one();
            leaving.await.expect("ended");
            assert!(!f.read(save::writing));
        });
        assert!(!f.modified(b), "the save's end reached the buffer");
        f.settle();
        assert!(f.conflict(b).is_none());
        assert_eq!(f.disk(&f.path("twin.txt")), b"mine first\n");
    }

    /// The fake `sudo` runs as this user. A `killed` file triggers termination after the safety copy.
    fn with_sudo(name: &str) -> Option<Fixture> {
        if ned_platform::RUNNING_ON_WINDOWS || !Path::new("/usr/bin/perl").exists() {
            return None;
        }
        let f = Fixture::with_services(name, |services, dir| {
            let script = r#"#!/bin/sh
shift 2
if [ -e "${0%/*}/killed" ]; then
  for last; do :; done
  eval "copy=\${$(($# - 3))}/\${$(($# - 2))}"
  printf 'the old text' > "$copy"; printf '3\n1:2\n%s' "$last" > "$copy.path"
  kill -KILL $$
fi
exec "$@"
"#;
            // Written by a child: a process another test starts meanwhile could inherit the open file.
            let sudo = dir.join("sudo");
            let written = std::process::Command::new("/bin/sh")
                .args(["-c", r#"printf %s "$2" > "$1" && chmod 700 "$1""#, "sh"])
                .arg(&sudo)
                .arg(script)
                .status();
            assert!(written.expect("a shell").success());
            let path = format!("{}:/usr/bin:/bin", dir.display());
            services.env = Arc::new(EnvPolicy::new([("PATH".into(), path.into())]));
            services.jobs = Jobs::start(services.rt.clone(), Arc::clone(&services.env)).expect("jobs");
        });
        f.core
            .update(|cx| {
                let option = cx
                    .editor()
                    .reg
                    .options
                    .id("files.root_helper")
                    .expect("the option");
                let sudo = store::SetRequest {
                    option,
                    scope: OptScope::Global,
                    value: Some("sudo".into()),
                    source: Source::Session,
                };
                store::set_now(cx, sudo).expect("set");
            })
            .expect("free");
        Some(f)
    }

    fn save_as_root(f: &Fixture, b: BufferId, path: &Path) {
        let mark = Privileged {
            host: Arc::from("here"),
            path: path.to_owned(),
        };
        f.core
            .update(|cx| cx.editor().buffers.get_mut(b).expect("buffer").ext.insert(mark))
            .expect("free");
    }

    /// Requiring the file to exist does not authorize overwriting a change made after the last check.
    #[test]
    fn a_guarded_save_as_root_keeps_a_change_made_while_it_waits() {
        use ned_core::files::save::{SaveGuard, save_guarded};

        let Some(f) = with_sudo("guarded-root") else {
            return;
        };
        let path = f.write("notes.txt", b"first\n");
        let b = f.find_settled(&path);
        save_as_root(&f, b, &path);
        f.insert(b, 0, "mine ");
        let guarded = async |change: bool| {
            let mut guard = SaveGuard {
                path: &path,
                version: f.read(|ed| ed.buffers.get(b).expect("buffer").version()),
                form: None,
                existed: Some(true),
            };
            let cancel = CancelToken::detached();
            let stat = f.core.services().vfs.stat(&path).await.expect("the file");
            let turn = write_turn(&f.core, &path, Some(&stat), &cancel);
            let turn = turn.await.expect("the turn");
            let mut saving = std::pin::pin!(save_guarded(&f.core, b, &cancel, &mut guard));
            f.io_step(saving.as_mut()).await; // before the hooks
            f.io_step(saving.as_mut()).await; // after the hooks
            let encode = f.hold_worker(Prio::Interactive);
            assert!(futures_util::poll!(&mut saving).is_pending());
            encode.await;
            assert!(futures_util::poll!(&mut saving).is_pending()); // at the turn
            if change {
                f.write("notes.txt", b"another writer\n");
            }
            drop(turn);
            saving.await
        };
        let err = f.run(guarded(true)).expect_err("the file changed");
        assert!(err.to_string().contains("changed on disk"), "{err}");
        assert_eq!(f.disk(&path), b"another writer\n");
        assert!(f.banner_shows(b));
        f.resolve(b, Resolution::KeepBuffer).expect("kept");
        f.run(guarded(false)).expect("after choosing");
        assert_eq!(f.disk(&path), b"mine first\n");
        assert_eq!(f.copies(), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_save_as_root_whose_helper_is_killed_names_the_copy() {
        let Some(f) = with_sudo("killed-helper") else {
            return;
        };
        let path = f.write("notes.txt", b"first\n");
        let b = f.find_settled(&path);
        save_as_root(&f, b, &path);
        f.insert(b, 0, "mine ");
        let killed = f.write("killed", b"");
        let err = f.save(b).expect_err("killed").to_string();
        let copies = f.copies();
        let copy = copies
            .iter()
            .find(|copy| copy.extension().is_none())
            .expect("the copy stays");
        assert!(err.contains(visit::shown(copy).as_ref()), "{err}");
        assert!(f.modified(b));
        std::fs::remove_file(killed).expect("removed");
        f.save(b).expect("the next save works");
        assert_eq!(f.disk(&path), b"mine first\n");
    }

    #[test]
    fn the_next_visit_names_a_copy_from_an_interrupted_save_once() {
        for (name, alias) in [("left-copy", false), ("left-copy-twin", true)] {
            let f = Fixture::new(name);
            let path = f.write("notes.txt", b"half\n");
            let real = ned_platform::path::canonical(&path).expect("real");
            let (first, mut about) = if alias {
                let twin = f.path("twin.txt");
                std::fs::hard_link(&path, &twin).expect("a hard link");
                let id = ned_platform::fs::local::path_id(&path)
                    .expect("there")
                    .expect("an id");
                // The device number can change across a restart.
                (twin, format!("3\n{}:{}\n", id.dev + 1, id.ino).into_bytes())
            } else {
                (path.clone(), b"3\n1:2\n".to_vec())
            };
            about.extend_from_slice(real.as_os_str().as_encoded_bytes());
            let dir = f.read(|ed| save_copies::dir(ed.ext.get::<Dirs>().expect("directories").state()));
            std::fs::create_dir_all(&dir).expect("made");
            // No process has this id.
            let copy = dir.join("0011223344556677-1-2-3-4294967294-0-0");
            std::fs::write(&copy, "the old text\n").expect("a copy");
            std::fs::write(copy.with_extension("path"), about).expect("what it is of");
            f.run(recover::at_startup(&f.core));
            assert_eq!(f.notices(&copy), 0, "said at the visit");
            let b = f.find_settled(&first);
            assert_eq!(f.notices(&copy), 1);
            assert_eq!(f.text(b), "half\n", "nothing is restored");
            if alias {
                assert_eq!(f.find_settled(&path), b);
            } else {
                f.core.update(|cx| cx.editor().kill_buffer(b)).expect("free");
                f.until("the copy to be marked", |_| copy.with_extension("told").exists());
                f.run(recover::at_startup(&f.core));
                f.find(&path);
            }
            assert_eq!(f.notices(&copy), 1, "said once");
            assert_eq!(f.disk(&copy), b"the old text\n", "and kept");
        }
    }

    /// `-Q` writes no state, so the copies of a write in place go into its private runtime directory.
    #[test]
    fn a_bare_editor_puts_no_copy_into_its_state() {
        let f = Fixture::new("bare-copies");
        f.core
            .update(|cx| {
                let bare = StartupInfo {
                    bare: true,
                    ..StartupInfo::default()
                };
                cx.editor().ext.insert(bare);
            })
            .expect("free");
        let (state, copies) = f.read(|ed| {
            let dirs = ed.ext.get::<Dirs>().expect("directories");
            (dirs.state().to_owned(), save_copies::dir(dirs.runtime()))
        });
        let listed = || {
            let entries = std::fs::read_dir(&state).into_iter().flatten().flatten();
            entries.map(|entry| entry.file_name()).collect::<Vec<_>>()
        };
        let before = listed();
        let path = f.write("notes.txt", b"first\n");
        std::fs::hard_link(&path, f.path("twin.txt")).expect("a hard link");
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        f.save(b).expect("saved");
        assert_eq!(f.disk(&f.path("twin.txt")), b"mine first\n", "in place");
        assert!(copies.is_dir(), "the copy went there");
        assert_eq!(std::fs::read_dir(&copies).expect("listed").count(), 0);
        assert_eq!(listed(), before);

        std::fs::remove_dir(&copies).expect("empty");
        std::fs::write(&copies, "a file in the way").expect("made");
        f.insert(b, 0, "more ");
        let err = f.save(b).expect_err("no place for the copy").to_string();
        assert!(err.contains(ned_platform::path::shown(&copies).as_ref()), "{err}");
        assert_eq!(f.disk(&path), b"mine first\n");
        assert_eq!(listed(), before);
    }

    #[test]
    fn taking_disk_before_and_during_a_save() {
        for started in [false, true] {
            take_during_save(started);
        }
    }

    fn take_during_save(started: bool) {
        let f = Fixture::new(if started {
            "take-during-write"
        } else {
            "take-before-write"
        });
        let path = f.write("notes.txt", b"first\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        f.write("notes.txt", b"another writer\n");
        set_long_ago(&path);
        f.run(async {
            assert_eq!(
                sync::check(&f.core, b).await.expect("check"),
                sync::Checked::Conflict
            );
            let cancel = CancelToken::detached();
            let asker = f.read(|ed| Asker::focused(ed, cancel.clone())).expect("a window");
            let mut saving = std::pin::pin!(save::save_interactive(&f.core, b, asker));
            assert!(futures_util::poll!(&mut saving).is_pending());
            f.answer_yes();
            f.before_final_stat(saving.as_mut()).await;
            f.io_step(saving.as_mut()).await; // the last look at the file
            if started {
                let mut taking = std::pin::pin!(resolve(&f.core, b, Resolution::TakeDisk, &cancel));
                f.plan_resolution(taking.as_mut()).await;
                let write = f.hold_io();
                assert!(futures_util::poll!(&mut saving).is_pending());
                assert!(f.read(|ed| {
                    marks::marks(ed, ed.buffers.get(b).expect("buffer")).contains(&FileMark::Busy)
                }));
                let waits_for_the_save = |result: Result<(), CmdError>| {
                    result.is_err_and(|err| err.to_string() == "The file is being saved; try again")
                };
                assert!(
                    waits_for_the_save(taking.await),
                    "a plan from before the write cannot settle"
                );
                assert!(waits_for_the_save(
                    resolve(&f.core, b, Resolution::TakeDisk, &cancel).await
                ));
                assert!(waits_for_the_save(
                    resolve(&f.core, b, Resolution::KeepBuffer, &cancel).await
                ));
                write.await;
                assert_eq!(saving.await.expect("save"), Saved::Written);
            } else {
                resolve(&f.core, b, Resolution::TakeDisk, &cancel)
                    .await
                    .expect("take disk");
                assert!(
                    saving.await.is_err(),
                    "the superseded snapshot must not be written"
                );
            }
        });
        let expected = if started {
            "mine first\n"
        } else {
            "another writer\n"
        };
        assert_eq!(f.disk(&path), expected.as_bytes());
        assert_eq!(f.text(b), expected);
        assert!(!f.modified(b));
    }

    #[test]
    fn a_save_never_treats_an_open_conflict_as_permission() {
        let (f, path, b) = conflicting("no-implicit-approval");
        let mut guard = save::SaveGuard {
            path: &path,
            version: f.read(|ed| ed.buffers.get(b).expect("buffer").version()),
            form: None,
            existed: Some(true),
        };
        let cancel = CancelToken::detached();
        assert!(
            f.run(save::save_guarded(&f.core, b, &cancel, &mut guard))
                .is_err()
        );
        assert!(f.run(save::save_with_receipt(&f.core, b, &cancel)).is_err());
        let asker = f.read(|ed| Asker::focused(ed, cancel)).expect("a window");
        assert!(f.run(save_some(&f.core, asker, false)).is_err());
        assert!(f.save(b).is_err());
        assert_eq!(f.disk(&path), b"second\n");
        assert_eq!(f.text(b), "mine first\n");
        assert!(f.modified(b) && f.banner_shows(b));
    }

    #[test]
    fn a_hex_view_must_ask_about_a_replacement_and_cannot_overwrite_a_later_revision() {
        let f = Fixture::new("hex-replacement");
        let path = f.write("notes.txt", b"first\n");
        set_long_ago(&path);
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        let disk = f.read(|ed| sync::state(ed, b).and_then(save::DiskVersion::synced));
        let other = f.write("other.txt", b"OTHER\n");
        set_long_ago(&other);
        std::fs::rename(other, &path).expect("replacement");
        f.run(async {
            let cancel = CancelToken::detached();
            let asker = f.read(|ed| Asker::focused(ed, cancel.clone())).expect("a window");
            let mut asking = std::pin::pin!(save::WriteTarget::confirm(
                &f.core,
                &path,
                disk.as_ref(),
                asker,
                || "Save anyway?".into()
            ));
            tokio::select! {
                target = &mut asking => panic!("no question: {target:?}"),
                () = f.wait_for_question() => {}
            }
            f.write("notes.txt", b"THIRD\n");
            set_long_ago(&path);
            f.answer_yes();
            let target = asking.await.expect("answer").expect("yes");
            if let Ok((turn, request)) = target.lock(&f.core, &cancel).await {
                let result = save::write_in_turn(&f.core, &path, turn, Bytes::new(), request).await;
                assert!(ned_platform::fs::not_as_expected(
                    &result.expect_err("stale answer")
                ));
            }
        });
        assert_eq!(f.disk(&path), b"THIRD\n");
        assert!(f.modified(b));
    }

    #[test]
    fn a_rewrite_during_the_last_stat_is_kept_with_or_without_a_watch_report() {
        for (name, report) in [("rewrite-reported", true), ("rewrite-silent", false)] {
            let f = Fixture::new(name);
            let path = f.write("notes.txt", b"first\n");
            set_long_ago(&path);
            let b = f.find_settled(&path);
            f.insert(b, 0, "mine ");
            f.run(async {
                let cancel = CancelToken::detached();
                let mut saving = std::pin::pin!(save(&f.core, b, &cancel));
                f.before_final_stat(saving.as_mut()).await;
                let release = f.hold_io();
                assert!(futures_util::poll!(&mut saving).is_pending());
                f.write("notes.txt", b"other\n");
                set_long_ago(&path);
                if report {
                    f.inject(&path, ChangeKind::Modified);
                }
                release.await;
                assert!(saving.await.is_err());
            });
            assert_eq!(f.disk(&path), b"other\n");
            assert!(f.modified(b) && f.banner_shows(b));
        }
    }

    #[test]
    fn a_rewrite_at_publication_cannot_hide_behind_an_unchanged_stat() {
        let (f, next) = at_save("same-stat-at-publication");
        let path = f.write("notes.txt", b"first\n");
        set_long_ago(&path);
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        let target = path.clone();
        next(Box::new(move || {
            std::fs::write(&target, b"other\n")?;
            set_long_ago(&target);
            Ok(())
        }));
        assert!(f.save(b).is_err());
        assert_eq!(f.disk(&path), b"other\n");
        assert!(f.modified(b) && f.banner_shows(b));
    }

    #[test]
    fn a_reported_rewrite_is_read_even_when_the_metadata_did_not_change() {
        let f = Fixture::new("same-stat");
        let path = f.write("notes.txt", b"first\n");
        set_long_ago(&path);
        let b = f.find_settled(&path);
        let rewrite = |bytes: &[u8]| {
            f.write("notes.txt", bytes);
            set_long_ago(&path);
            f.inject(&path, ChangeKind::Modified);
        };
        rewrite(b"FIRST\n");
        f.until("the reload", |f| f.text(b) == "FIRST\n");
        f.insert(b, 0, "mine ");
        rewrite(b"third\n");
        f.until("the conflict", |f| f.conflict(b).is_some());
        assert_eq!(f.text(b), "mine FIRST\n");
        // A change of the metadata alone is no reason to read.
        f.resolve(b, Resolution::KeepBuffer).expect("kept");
        f.write("notes.txt", b"FORTH\n");
        set_long_ago(&path);
        f.inject(&path, ChangeKind::Metadata);
        f.settle();
        assert!(f.conflict(b).is_none());
    }

    #[test]
    fn a_read_error_stops_a_root_save_before_hooks_edit_the_buffer() {
        let fail_reads = Arc::new(std::sync::OnceLock::new());
        let f = Fixture::with_vfs("root-read-error", |inner| {
            Arc::new(AtSave {
                inner,
                fail_reads: Arc::clone(&fail_reads),
                act: Arc::default(),
                hold: None,
            })
        });
        let path = f.write("notes.txt", b"first\n");
        let b = f.find_settled(&path);
        save_as_root(&f, b, &path);
        f.insert(b, 0, "mine ");
        f.pre_save(Scope::Buffer(b), |cx, working| {
            cx.edit(working)
                .expect("writable")
                .insert(0, "hook ")
                .expect("insert");
        });
        fail_reads.set(path.clone()).expect("start failing reads");
        f.inject(&path, ChangeKind::Modified);
        let err = f.save(b).expect_err("could not verify the file");
        assert!(err.to_string().contains("could not be read"), "{err}");
        assert_eq!(f.text(b), "mine first\n");
        assert_eq!(f.disk(&path), b"first\n");
    }

    #[test]
    fn a_watch_report_and_a_retry_cannot_authorize_an_unreadable_file() {
        if !ned_platform::test_tools::unix_only("A writable file without read permission uses Unix modes") {
            return;
        }
        let f = Fixture::new("same-stat-unreadable");
        let path = f.write("notes.txt", b"first\n");
        ned_platform::test_tools::set_mode(&path, 0o600).expect("private");
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        f.save(b).expect("saved");
        ned_platform::test_tools::set_mode(&path, 0o200).expect("write-only");
        f.insert(b, 0, "all ");
        for _ in 0..2 {
            let file = f.read(|ed| save::EditedFile::of(ed.buffers.get(b).expect("open")).expect("file"));
            assert!(f.run(file.save(&f.core, &CancelToken::detached())).is_err());
        }
        assert!(f.save(b).is_err());
        assert!(f.save(b).is_err());
        f.inject(&path, ChangeKind::Modified);
        f.settle();
        f.insert(b, 0, "is ");
        assert!(f.save(b).is_err());
        assert!(f.modified(b));
        ned_platform::test_tools::set_mode(&path, 0o600).expect("readable");
        assert_eq!(f.disk(&path), b"mine first\n");
        f.save(b).expect("verified");
        assert_eq!(f.disk(&path), b"is all mine first\n");
    }

    #[test]
    fn a_command_rechecks_the_requested_link_even_when_it_reused_the_targets_buffer() {
        let f = Fixture::new("save-requested-link");
        let first = f.write("a.txt", b"same\n");
        let second = f.write("b.txt", b"same\n");
        let link = f.path("link.txt");
        if !ned_platform::test_tools::symlink_or_skip("a.txt", &link) {
            return;
        }
        let b = f.find_settled(&first);
        assert_eq!(f.noselect(&link).expect("link opens"), b);
        f.insert(b, 0, "mine ");
        let mut file = f.read(|ed| save::EditedFile::of(ed.buffers.get(b).expect("open")).expect("file"));
        file.include(&link);
        f.before_saving(move || {
            std::fs::remove_file(&link).expect("unlink");
            ned_platform::test_tools::symlink("b.txt", &link).expect("link to b");
        });
        assert!(f.run(file.save(&f.core, &CancelToken::detached())).is_err());
        assert_eq!(f.disk(&first), b"same\n");
        assert_eq!(f.disk(&second), b"same\n");
        assert!(f.modified(b));
    }

    #[test]
    fn a_guarded_save_keeps_its_file_form_across_a_wait_and_a_retry() {
        let f = Fixture::new("save-guarded-form");
        let path = f.write("a.txt", b"first\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        let mut guard = f
            .core
            .update(|cx| {
                let ed = cx.editor();
                ed.flush(b);
                let buffer = ed.buffers.get(b).expect("open");
                save::SaveGuard {
                    path: &path,
                    version: buffer.version(),
                    form: Some(buffer.form()),
                    existed: Some(true),
                }
            })
            .expect("the editor is free");
        let cancel = CancelToken::detached();
        f.run(async {
            let turn = save_turn(&f.core, b, &cancel).await.expect("first save");
            let mut saving = std::pin::pin!(save::save_guarded(&f.core, b, &cancel, &mut guard));
            assert!(futures_util::poll!(&mut saving).is_pending());
            set_encoding(&f.core, b, "utf-16le", &cancel)
                .await
                .expect("encoding");
            drop(turn);
            assert!(saving.await.expect("skipped").is_none());
        });
        assert!(
            f.run(save::save_guarded(&f.core, b, &cancel, &mut guard))
                .expect("retry")
                .is_none()
        );
        assert_eq!(f.disk(&path), b"first\n");
        assert_eq!(f.text(b), "mine first\n");
    }

    #[test]
    fn a_command_rechecks_the_edited_version_after_encoding() {
        let f = Fixture::new("save-edited-version");
        let path = f.write("a.txt", b"first\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        let file = f.read(|ed| save::EditedFile::of(ed.buffers.get(b).expect("open")).expect("file"));
        f.run(async {
            let cancel = CancelToken::detached();
            let mut saving = std::pin::pin!(file.save(&f.core, &cancel));
            f.encode_save(saving.as_mut()).await;
            f.insert(b, 0, "later ");
            assert!(saving.await.is_err());
        });
        assert_eq!(f.disk(&path), b"first\n");
        assert_eq!(f.text(b), "later mine first\n");
        assert!(f.modified(b));
    }

    #[test]
    fn a_deleted_file_s_modified_buffer_keeps_its_edits_for_a_save() {
        let f = Fixture::new("modified-deleted");
        let path = f.write("gone.txt", b"text\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "unsaved ");
        std::fs::remove_file(&path).expect("deleted");
        assert_eq!(
            f.run(sync::check(&f.core, b)).expect("check"),
            sync::Checked::Deleted
        );
        assert!(!f.banner_shows(b));
        assert_eq!(f.text(b), "unsaved text\n");
        assert!(f.modified(b));
        f.save(b).expect("saved without a question");
        assert_eq!(f.disk(&path), b"unsaved text\n");
        assert!(!f.modified(b));
    }

    #[test]
    fn bytes_that_no_longer_decode_turn_an_unmodified_buffer_raw() {
        let f = Fixture::new("raw-reload");
        let path = f.write("t.txt", b"cafe\n");
        let b = f.find_settled(&path);
        f.write("t.txt", b"caf\xe9\n");
        f.inject(&path, ChangeKind::Modified);
        f.until("the raw view", |f| f.text(b) == "caf\\351\n");
        assert!(f.read(|ed| sync::state(ed, b).is_some_and(|s| s.is_raw())));
        assert!(f.save(b).is_err(), "a raw view is never saved over the file");
        assert_eq!(f.disk(&path), b"caf\xe9\n");
        for bytes in [&b"caf\xe8\n"[..], b"tea\n"] {
            f.write("t.txt", bytes);
            f.run(sync::check(&f.core, b)).expect("check");
        }
        assert_eq!(f.text(b), "tea\n");
        f.run(set_encoding(&f.core, b, "Windows 1252", &CancelToken::detached()))
            .expect("reopened");
        assert_eq!(undo_all(&f, b), ["cafe\n"]);
    }

    fn undo_all(f: &Fixture, b: BufferId) -> Vec<String> {
        let view = f.window();
        let mut texts = Vec::new();
        while f
            .core
            .update(|cx| undo(cx, view, 1, !texts.is_empty()))
            .expect("free")
            .is_ok()
        {
            texts.push(f.text(b));
        }
        texts
    }

    #[test]
    fn an_undo_after_reopening_a_raw_view_goes_past_its_escapes() {
        let f = Fixture::new("raw-undo");
        let path = f.write("t.txt", b"cafe\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "my ");
        f.write("t.txt", b"caf\xe9\n");
        f.run(sync::check(&f.core, b)).expect("check");
        f.resolve(b, Resolution::TakeDisk).expect("taken");
        assert_eq!(f.text(b), "caf\\351\n");
        f.run(set_encoding(&f.core, b, "Windows 1252", &CancelToken::detached()))
            .expect("reopened");
        assert_eq!(f.text(b), "café\n");
        assert!(!f.modified(b));
        assert_eq!(undo_all(&f, b), ["my cafe\n", "cafe\n"], "the edits come back");
        f.save(b).expect("text saves");
        assert_eq!(f.disk(&path), b"cafe\n");
    }

    #[test]
    fn editing_a_raw_view_does_not_put_its_escapes_in_writable_history() {
        let f = Fixture::new("raw-edited-undo");
        let path = f.write("t.txt", b"caf\xe9\n");
        let view = f.window();
        let b = f.run(async {
            let (b, _) = f.core.update(|cx| visit::visit(cx, &path)).expect("free");
            f.core
                .update(|cx| cx.editor().show_buffer(view, b))
                .expect("free");
            let loaded = visit::load(&f.core, b, &CancelToken::detached()).await;
            assert_eq!(loaded.expect("a raw view"), Loaded::Raw);
            b
        });
        f.core
            .update(|cx| {
                cx.editor()
                    .buffers
                    .get_mut(b)
                    .expect("buffer")
                    .flags
                    .remove(BufferFlags::READ_ONLY);
            })
            .expect("free");
        f.insert(b, 0, "x");
        assert_eq!(f.text(b), "xcaf\\351\n");
        f.run(async {
            let cancel = CancelToken::detached();
            let mut reopening = std::pin::pin!(set_encoding(&f.core, b, "Windows 1252", &cancel));
            assert!(futures_util::poll!(&mut reopening).is_pending());
            f.answer_yes();
            reopening.await.expect("reopened");
        });
        assert_eq!(f.text(b), "café\n");
        assert!(undo_all(&f, b).is_empty());
        f.save(b).expect("save");
        assert_eq!(f.disk(&path), b"caf\xe9\n");
    }

    struct SaveHook<F>(F);

    impl<F: Fn(AsyncCx, BufferId, CancelToken) -> ScriptTask> ned_core::value::ScriptFn for SaveHook<F> {
        fn call(&self, _core: &AsyncCx, _args: Vec<Value>) -> Result<Value, ned_core::value::ScriptError> {
            Ok(Value::Nil)
        }

        fn start(
            &self,
            core: &AsyncCx,
            args: Vec<Value>,
            cancel: CancelToken,
        ) -> ned_core::value::ScriptTask {
            (self.0)(
                core.clone(),
                args[0].as_buffer().expect("saving a buffer"),
                cancel,
            )
        }

        fn origin(&self) -> ned_core::value::SourceLoc {
            ned_core::value::SourceLoc {
                file: Arc::from("test"),
                line: 1,
            }
        }
    }

    #[test]
    fn a_pre_save_hook_cannot_save_its_own_buffer() {
        let f = Fixture::new("nested-save");
        let path = f.write("n.txt", b"body\n");
        let b = f.find_settled(&path);
        let refused = Rc::new(std::cell::Cell::new(None));
        let result = Rc::clone(&refused);
        f.pre_save_task(move |core, buffer, cancel| {
            let result = Rc::clone(&result);
            Box::pin(async move {
                result.set(Some(save(&core, buffer, &cancel).await.is_err()));
                Ok(Value::Nil)
            })
        });
        f.insert(b, 0, "x");
        f.save(b).expect("the save ends instead of waiting for itself");
        assert_eq!(refused.get(), Some(true), "the hook's save was refused");
        assert_eq!(f.disk(&path), b"xbody\n");
    }

    #[test]
    fn a_fifo_is_refused_without_blocking() {
        if !ned_platform::test_tools::unix_only("A FIFO: Windows has no named pipes in the file system.") {
            return;
        }
        let f = Fixture::new("fifo");
        let fifo = f.path("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        let view = f.window();
        let refused = f
            .run(visit::find(&f.core, view, &fifo, &CancelToken::detached()))
            .expect_err("not a regular file");
        assert!(refused.to_string().contains("not a regular file"), "{refused}");
        let next = f.write("next.txt", b"ok\n");
        let b = f.find(&next);
        assert_eq!(f.text(b), "ok\n", "the I/O class is free");
    }

    fn recovery_draft(f: &Fixture) -> (PathBuf, BufferId, PathBuf) {
        let dirs = ned_platform::dirs::Dirs::under(&f.dir, "recovery").expect("state");
        let path = f.write("notes.txt", b"first\n");
        set_long_ago(&path);
        let b = f.find(&path);
        f.insert(b, 0, "mine ");
        f.core.update(|cx| cx.editor().ext.insert(dirs)).expect("free");
        let session = f
            .run(recover::write_now(&f.core, PATIENCE, &CancelToken::never()))
            .expect("write")
            .expect("draft");
        (session, b, path)
    }

    #[test]
    fn restart_keeps_a_draft_if_the_visit_moves_during_planning() {
        let f = Fixture::new("recover-rename");
        let (dir, b, path) = recovery_draft(&f);
        f.undo();
        f.run(async {
            let session = recover::sessions(&f.core).await.remove(0);
            let cancel = CancelToken::never();
            let mut restore = std::pin::pin!(recover::restore(
                &f.core,
                None,
                &session,
                &session.copies[0],
                recover::Over::Source,
                &cancel
            ));
            f.before_recovery_plan(restore.as_mut()).await;

            let planning = f.hold_worker(Prio::Interactive);
            assert!(futures_util::poll!(&mut restore).is_pending());
            let other = f.path("other.txt");
            std::fs::rename(&path, &other).expect("move");
            f.core.update(|cx| visit::renamed(cx, b, other)).expect("renamed");
            planning.await;
            assert!(restore.await.is_err());
        });
        assert_eq!(f.text(b), "first\n");
        assert_eq!(f.run(recover::restore_all(&f.core, &dir)), 1);
    }

    #[test]
    fn restart_keeps_a_draft_if_its_file_changes_at_the_last_moment() {
        let f = Fixture::new("recover-late-change");
        let (dir, b, path) = recovery_draft(&f);
        f.undo();
        f.run(async {
            let mut restoring = std::pin::pin!(recover::restore_all(&f.core, &dir));
            f.io_step(restoring.as_mut()).await; // list sessions
            f.io_step(restoring.as_mut()).await; // read MANIFEST
            f.io_step(restoring.as_mut()).await; // check the copy exists
            f.before_recovery_plan(restoring.as_mut()).await;

            let planning = f.hold_worker(Prio::Interactive);
            assert!(futures_util::poll!(restoring.as_mut()).is_pending());
            planning.await;

            // The plan is ready. Only the final read of the file waits for the disk.
            let look = f.hold_io();
            assert!(futures_util::poll!(restoring.as_mut()).is_pending());
            f.write("notes.txt", b"theirs\n");
            look.await;
            assert_eq!(restoring.await, 0);
        });
        assert_eq!(f.text(b), "first\n");
        assert_eq!(f.disk(&path), b"theirs\n");
        let sessions = f.run(recover::sessions(&f.core));
        assert_eq!(sessions.len(), 1, "the copy waits");
        assert_eq!(f.disk(&dir.join(&sessions[0].copies[0].name)), b"mine first\n");
    }

    #[test]
    fn restart_keeps_a_draft_when_its_file_became_a_directory() {
        let f = Fixture::new("recover-directory");
        let (session, b, path) = recovery_draft(&f);
        f.core.update(|cx| cx.editor().kill_buffer(b)).expect("free");
        std::fs::remove_file(&path).expect("remove");
        std::fs::create_dir(&path).expect("directory");
        struct Lister(BufferId);

        impl DirVisitor for Lister {
            fn visit(
                &self,
                _: AsyncCx,
                _: PathBuf,
                _: Option<ViewId>,
                _: CancelToken,
            ) -> LocalBoxFuture<'static, Result<BufferId, CmdError>> {
                let listing = self.0;
                Box::pin(async move { Ok(listing) })
            }
        }

        let listing = f
            .core
            .update(|cx| {
                let ed = cx.editor();
                let listing = ed.create_buffer(BufferSpec::scratch("listing"));
                let unit = ed.units.open("lister");
                Registrar::new(ed, unit, OwnerClass::Package).dir_visitor(Rc::new(Lister(listing)));
                listing
            })
            .expect("free");
        assert_eq!(f.run(recover::restore_all(&f.core, &session)), 0);
        assert_eq!(f.text(listing), "");
        std::fs::remove_dir(&path).expect("directory gone");
        assert_eq!(f.run(recover::restore_all(&f.core, &session)), 1);
        let restored = f.read(|ed| ed.buffers.visiting(&path)).expect("visited file");
        assert_eq!(f.text(restored), "mine first\n");
        assert!(f.modified(restored));
    }

    #[test]
    fn overlapping_file_prompt_starts_in_the_opening_files_remote_directory() {
        use ned_core::command::ArgSpec;
        use ned_core::prompt::{self, Asker, buffer};
        let f = Fixture::new("remote-opening");
        let path = Path::new("/ssh:host:/project/src/slow.txt");
        let cancel = CancelToken::detached();
        let release = f.hold_io();
        f.run(async {
            let mut find = std::pin::pin!(visit::find(&f.core, f.window(), path, &cancel));
            assert!(futures_util::poll!(&mut find).is_pending());
            let quit = CancelToken::detached();
            let asker = Asker::for_task(&f.core, quit.clone()).unwrap().unwrap();
            let frame = asker.frame;
            let spec = ArgSpec::File {
                prompt: "File: ".into(),
                must_exist: false,
                dir_only: false,
            };
            let mut second = std::pin::pin!(prompt::ask(&f.core, asker, &spec, None));
            assert!(futures_util::poll!(&mut second).is_pending());
            let input = f
                .core
                .read(|r| {
                    let ed = r.editor();
                    buffer::input(ed, buffer::innermost(ed, frame)?)
                })
                .unwrap()
                .unwrap();
            assert_eq!(
                buffer::file_of(&format!("{input}next.txt"), Path::new("")),
                path.with_file_name("next.txt")
            );
            quit.cancel();
            assert!(matches!(second.await, Err(CmdError::Cancelled)));
            cancel.cancel();
            release.await;
            assert!(matches!(find.await, Err(CmdError::Cancelled)));
        });
    }

    #[test]
    fn the_file_visit_owns_the_window_before_the_first_stat_answers() {
        let f = Fixture::new("opening-window");
        let path = f.write("slow.txt", b"disk");
        let view = f.window();
        let original = f.find(&f.write("original.txt", b"one\ntwo\nthree\nfour\n"));
        let original_text = f.text(original);
        let cancel = CancelToken::detached();
        let release = f.hold_io();
        f.run(async {
            let mut find = std::pin::pin!(visit::find(&f.core, view, &path, &cancel));
            assert!(futures_util::poll!(&mut find).is_pending());
            let loading = f.shown().expect("opening buffer");
            assert_ne!(loading, original);
            f.core
                .update(|cx| {
                    let b = cx.editor().buffers.get(loading).expect("opening");
                    assert!(b.name().contains("slow.txt"));
                    assert!(cx.edit(loading).and_then(|mut tx| tx.insert(0, "typed")).is_err());
                    cx.editor().show_buffer(view, original);
                    cx.editor()
                        .views
                        .get_mut(view)
                        .expect("window")
                        .layout
                        .set_top(ned_layout::Top::at(2));
                })
                .expect("free");
            let quit = CancelToken::detached();
            let mut second = std::pin::pin!(visit::find(&f.core, view, &path, &quit));
            assert!(futures_util::poll!(&mut second).is_pending());
            quit.cancel();
            assert!(matches!(second.await, Err(CmdError::Cancelled)));
            assert_eq!(f.shown(), Some(original), "quitting restores the previous buffer");
            assert_eq!(
                f.core
                    .read(|r| r.editor().views.get(view).expect("window").layout.top().block)
                    .expect("free"),
                2
            );
            release.await;
            assert!(matches!(find.await, Err(CmdError::Cancelled)));
            assert_eq!(f.shown(), Some(original));
            assert_eq!(f.text(original), original_text);
        });
    }

    /// Run `meanwhile` after the revert reads the file but before it applies the result.
    fn revert_with(
        name: &str,
        meanwhile: impl AsyncFnOnce(&Fixture, BufferId),
    ) -> (Fixture, PathBuf, BufferId, Result<(), CmdError>) {
        let f = Fixture::new(name);
        let path = f.write("notes.txt", b"first\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        f.write("notes.txt", b"second\n");
        let opts = RevertOpts {
            noconfirm: true,
            ..RevertOpts::default()
        };
        let reverted = f.run(async {
            let cancel = CancelToken::detached();
            let mut reverting = std::pin::pin!(revert(&f.core, b, opts, &cancel));
            f.io_step(reverting.as_mut()).await; // the stat
            f.io_step(reverting.as_mut()).await; // the bytes
            f.io_step(reverting.as_mut()).await; // whether the file is writable
            meanwhile(&f, b).await;
            reverting.await.map(drop)
        });
        (f, path, b, reverted)
    }

    #[test]
    fn a_revert_does_not_hide_a_newer_change() {
        let (f, _, b, reverted) = revert_with("revert-newer", async |f, b| {
            f.write("notes.txt", b"third version\n");
            let checked = sync::check(&f.core, b).await.expect("check");
            assert_eq!(checked, sync::Checked::Conflict);
        });
        assert!(reverted.is_err());
        assert_eq!(f.text(b), "mine first\n");
        assert!(f.modified(b) && f.banner_shows(b));
        // The change the watch reports may be the one the revert read.
        let (f, _, b, reverted) = revert_with("revert-same", async |f, b| {
            let checked = sync::check(&f.core, b).await.expect("check");
            assert_eq!(checked, sync::Checked::Conflict);
        });
        reverted.expect("reverted");
        assert_eq!(f.text(b), "second\n");
        assert!(!f.modified(b) && !f.banner_shows(b));
    }

    #[test]
    fn a_revert_waits_for_a_reported_write_even_before_the_watcher_reads_it() {
        let (f, _, b, reverted) = revert_with("revert-reported", async |f, _| {
            let path = f.write("notes.txt", b"third version\n");
            f.inject(&path, ChangeKind::Modified);
        });
        assert!(reverted.is_err());
        assert_eq!(f.text(b), "mine first\n");
        assert!(f.modified(b));
        f.until("the newer conflict", |f| f.banner_shows(b));
        assert_eq!(f.conflict(b).unwrap().theirs, Text::from("third version\n"));
    }

    #[test]
    fn a_revert_leaves_a_buffer_that_now_visits_another_file() {
        let (f, _, b, reverted) = revert_with("revert-rebound", async |f, b| {
            f.core
                .update(|cx| {
                    let buffer = cx.editor().buffers.get_mut(b).expect("the buffer");
                    buffer.file.as_mut().expect("a file").path = f.path("other.txt");
                })
                .expect("free");
        });
        assert!(reverted.is_err());
        assert_eq!(f.text(b), "mine first\n");
    }

    #[test]
    fn a_revert_does_not_hide_a_save_that_is_writing() {
        let f = Fixture::new("revert-writing");
        let path = f.write("notes.txt", b"first\n");
        let b = f.find_settled(&path);
        f.insert(b, 0, "mine ");
        let opts = RevertOpts {
            noconfirm: true,
            ..RevertOpts::default()
        };
        f.run(async {
            let cancel = CancelToken::detached();
            let mut reverting = std::pin::pin!(revert(&f.core, b, opts, &cancel));
            for _ in ["the stat", "the bytes", "whether the file is writable"] {
                f.io_step(reverting.as_mut()).await;
            }
            let mut saving = std::pin::pin!(save(&f.core, b, &cancel));
            f.before_final_stat(saving.as_mut()).await;
            f.io_step(saving.as_mut()).await; // the last look at the file
            let write = f.hold_io();
            assert!(futures_util::poll!(&mut saving).is_pending());
            assert!(reverting.await.is_err());
            write.await;
            assert_eq!(saving.await.expect("saved"), Saved::Written);
        });
        assert_eq!(f.disk(&path), b"mine first\n");
        assert_eq!(f.text(b), "mine first\n");
        assert!(!f.modified(b));
    }

    #[test]
    fn a_revert_does_not_undo_a_save_or_an_encoding_chosen_meanwhile() {
        let (f, path, b, reverted) = revert_with("revert-saved", async |f, b| {
            let cancel = CancelToken::detached();
            assert!(save(&f.core, b, &cancel).await.is_err(), "the change is news");
            resolve(&f.core, b, Resolution::KeepBuffer, &cancel)
                .await
                .expect("kept");
            save(&f.core, b, &cancel).await.expect("written over it");
        });
        assert!(reverted.is_err());
        assert_eq!(f.text(b), "mine first\n");
        assert_eq!(f.disk(&path), b"mine first\n");
        let (f, _, b, reverted) = revert_with("revert-encoding", async |f, b| {
            let cancel = CancelToken::detached();
            set_encoding(&f.core, b, "UTF-8 with BOM", &cancel)
                .await
                .expect("chosen");
        });
        assert!(reverted.is_err());
        assert!(f.read(|ed| ed.buffers.get(b).is_some_and(|b| b.meta().bom)));
    }

    #[test]
    fn a_revert_checks_again_whether_the_user_may_write_the_file() {
        // Windows has the read-only attribute in place of the mode bits (the owner's write bit).
        let chmod = |path: &Path, mode: u32| {
            ned_platform::fs::ops::set_permissions(path, mode).expect("chmod");
        };
        let revert_now = |f: &Fixture, b| {
            let opts = RevertOpts {
                noconfirm: true,
                ..RevertOpts::default()
            };
            f.run(revert(&f.core, b, opts, &CancelToken::detached()))
                .expect("reverted");
        };
        let read_only = |f: &Fixture, b| {
            f.read(|ed| {
                ed.buffers
                    .get(b)
                    .expect("the buffer")
                    .flags
                    .contains(BufferFlags::READ_ONLY)
            })
        };
        let f = Fixture::new("recheck");
        let path = f.write("locked.txt", b"text\n");
        chmod(&path, 0o444);
        let b = f.find_settled(&path);
        assert!(read_only(&f, b));
        chmod(&path, 0o644);
        revert_now(&f, b);
        assert!(!read_only(&f, b), "unlocked");
        assert_eq!(f.read(|ed| marks::read_only_why(ed, b)), None);
        // The mode-line lock uses `NotWritable` to offer `file.sudo_edit`.
        chmod(&path, 0o444);
        revert_now(&f, b);
        assert_eq!(
            f.read(|ed| marks::read_only_why(ed, b)),
            Some(ReadOnlyWhy::NotWritable)
        );
        // Made read-only by the user, it stays so whatever the file allows.
        f.core
            .update(|cx| {
                let buffer = cx.editor().buffers.get_mut(b).expect("the buffer");
                buffer.set_read_only(true);
            })
            .expect("free");
        chmod(&path, 0o644);
        revert_now(&f, b);
        assert!(read_only(&f, b));
        assert_eq!(f.read(|ed| marks::read_only_why(ed, b)), Some(ReadOnlyWhy::Made));
    }

    /// Windows can mark folders read-only for custom icons or names while still allowing writes.
    #[test]
    fn a_read_only_windows_folder_takes_new_files_and_protected_files_still_ask() {
        if !ned_platform::RUNNING_ON_WINDOWS {
            return;
        }
        let f = Fixture::new("marked-folder");
        let dir = f.path("marked");
        std::fs::create_dir(&dir).expect("a directory");
        let path = f.write("marked/locked.txt", b"text\n");
        ned_platform::test_tools::set_mode(&path, 0o444).expect("the file's mark");
        ned_platform::test_tools::set_mode(&dir, 0o555).expect("the folder's mark");
        let new = f.find_settled(&dir.join("new.txt"));
        assert_eq!(f.read(|ed| marks::read_only_why(ed, new)), None);
        let locked = f.find_settled(&path);
        f.core
            .update(|cx| {
                let buffer = cx.editor().buffers.get_mut(locked).expect("the buffer");
                buffer.flags.remove(BufferFlags::READ_ONLY);
            })
            .expect("free");
        f.insert(locked, 0, "x");
        let cancel = CancelToken::detached();
        f.run(async {
            let mut saving = std::pin::pin!(save(&f.core, locked, &cancel));
            tokio::select! {
                saved = &mut saving => panic!("ended without a question: {saved:?}"),
                () = f.wait_for_question() => {}
            }
            cancel.cancel();
            assert!(matches!(saving.await, Err(CmdError::Cancelled)));
        });
        assert_eq!(f.disk(&path), b"text\n");
        for (path, mode) in [(&dir, 0o755), (&path, 0o644)] {
            ned_platform::test_tools::set_mode(path, mode).expect("cleaned up");
        }
    }

    #[test]
    fn a_new_file_in_a_directory_the_user_may_not_write_opens_locked() {
        if !ned_platform::test_tools::unix_only(
            "Unix modes: the hint names file.sudo_edit, and a read-only directory still takes new files on Windows.",
        ) {
            return;
        }
        let f = Fixture::new("protected-dir");
        let dir = f.path("shut");
        std::fs::create_dir(&dir).expect("a directory");
        ned_platform::test_tools::set_mode(&dir, 0o555).expect("chmod");
        let b = f.find_settled(&dir.join("new.txt"));
        let said = f.read(|ed| {
            ed.messages
                .lines()
                .any(|m| &**m == "File not found and directory write-protected")
        });
        // Restore write access for cleanup even if an assertion fails.
        ned_platform::test_tools::set_mode(&dir, 0o755).expect("chmod");
        assert_eq!(
            f.read(|ed| marks::read_only_why(ed, b)),
            Some(ReadOnlyWhy::NotWritable),
            "as Emacs opens it"
        );
        assert!(said, "Emacs' words");
        let free = f.find_settled(&f.path("fresh.txt"));
        assert_eq!(f.read(|ed| marks::read_only_why(ed, free)), None);
    }
}
