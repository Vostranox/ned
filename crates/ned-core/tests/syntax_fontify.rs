// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

#[path = "../../ned-lang/tests/fontify/corpus.rs"]
mod corpus;

mod syntax_fontify {
    use std::ops::Range;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use arc_swap::ArcSwap;
    use ned_base::{BufferId, CpuPool, InterruptState, ManualClock, PoolConfig, Prio, ViewId};
    use ned_core::AsyncCx;
    use ned_core::buffer::{BufferKind, BufferSpec};
    use ned_core::cx::Cx;
    use ned_core::edit::commit::commit_buffer;
    use ned_core::editor::Editor;
    use ned_core::mode::activate::set_major;
    use ned_core::option::{OptScope, SetRequest, Source, store};
    use ned_core::registry::{OwnerClass, Registrar};
    use ned_core::runtime::{ServiceLane, Services, StallOracle, Stopwatch, UiWaker, service_lane};
    use ned_core::syntax::barrier::{await_first_highlight, await_fresh, await_tree};
    use ned_core::syntax::chunks::{ChunkKind, EDIT_BUDGET};
    use ned_core::syntax::fontify::{self, FontifyStats};
    use ned_core::syntax::languages::{self, prepare};
    use ned_core::syntax::sched::{self, HoldFlags};
    use ned_core::syntax::state::{MAX_CHUNKS, state};
    use ned_core::value::Value;
    use ned_display::{ClipboardClient, MetricsTable, RouteEpoch, Snapshot, publish_channel};
    use ned_layout::view::Top;
    use ned_platform::fs::LocalVfs;
    use ned_platform::proc::NullInspector;
    use ned_platform::test_tools::thread_run_queue_time;
    use ned_platform::watch::WatchHub;
    use ned_proc::{EnvPolicy, Jobs};
    use ned_store::StoreService;
    use ned_text::{SelectionSet, Text};
    use tokio::runtime::Runtime;
    use tokio::task::LocalSet;

    use super::corpus;

    struct Fixture {
        core: AsyncCx,
        rt: Runtime,
        clock: ManualClock,
        _lane: ServiceLane,
    }

    impl Fixture {
        fn new() -> Self {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            let (core_tx, lane) = service_lane();
            let (publisher, _subscriber) =
                publish_channel(Snapshot::default(), Arc::new(|| {}), Arc::new(|| {}));
            let cpu = CpuPool::new(PoolConfig {
                cpu_permits: 2,
                io_workers: 1,
            });
            let clock = ManualClock::new();
            let route = RouteEpoch::new();
            let services = Services {
                clock: Arc::new(clock.clone()),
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
            let mut editor = Editor::new(route);
            let unit = editor.units.open("ned-core");
            ned_core::install(&mut Registrar::new(&mut editor, unit, OwnerClass::Base))
                .expect("the core registers");
            editor.start(PathBuf::from("/"), (640, 840), 1.0);
            Self {
                core: AsyncCx::new(editor, services),
                rt,
                clock,
                _lane: lane,
            }
        }

        fn update<R>(&self, f: impl FnOnce(&mut Cx<'_>) -> R) -> R {
            self.core.update(f).expect("free")
        }

        fn read<R>(&self, f: impl FnOnce(&Editor) -> R) -> R {
            self.core.read(|r| f(r.editor())).expect("free")
        }

        fn window(&self) -> ViewId {
            self.read(|ed| ed.focused_frame().and_then(|f| ed.focused_view(f)))
                .expect("a window")
        }

        fn shown(&self, name: &str, text: &str, mode: &str, top: u32) -> BufferId {
            let view = self.window();
            self.update(|cx| {
                let mode = cx.editor().reg.modes.id(mode).expect("the mode");
                let spec = BufferSpec::new(name, BufferKind::File).with_text(Text::from(text));
                let b = cx.editor().create_buffer(spec);
                set_major(cx, b, mode).expect("a major mode");
                let ed = cx.editor();
                ed.show_buffer(view, b);
                b
            });
            self.scroll(top);
            self.read(|ed| ed.views.get(view).map(|v| v.buffer))
                .expect("the window's buffer")
        }

        /// Move point into view so redisplay won't undo the scroll.
        fn scroll(&self, top: u32) {
            let view = self.window();
            self.update(|cx| {
                let ed = cx.editor();
                let Some(b) = ed.views.get(view).map(|v| v.buffer) else {
                    return;
                };
                let at = ed.buffers.get(b).map_or(0, |b| b.text().line_range(top).start);
                if let Some(v) = ed.views.get_mut(view) {
                    v.layout.set_top(Top::at(top));
                    v.sels = SelectionSet::new(at);
                    v.visible = None;
                }
            });
        }

        async fn prepare(&self, name: &str) {
            let id = self
                .read(|ed| languages::languages(ed).by_name(name))
                .expect("built in");
            prepare(&self.core, id).await.expect("it prepares");
        }

        /// Ranges must be ordered and disjoint in the original text.
        fn edit(&self, b: BufferId, edits: &[(Range<usize>, &str)]) {
            self.update(|cx| {
                let mut shift = 0isize;
                {
                    let mut tx = cx.edit(b).expect("editable");
                    for (range, text) in edits {
                        let at = range.start.saturating_add_signed(shift);
                        tx.replace(at..at + range.len(), text).expect("replaced");
                        shift += text.len() as isize - range.len() as isize;
                    }
                }
                commit_buffer(cx, b);
            });
        }

        fn refresh(&self, b: BufferId) {
            self.update(|cx| {
                // This fixture drives the scheduler without the core loop's publish step.
                let ed = cx.editor();
                if ed.views.values().any(|v| {
                    v.buffer == b
                        && ed
                            .buffers
                            .get(b)
                            .is_some_and(|b| v.visible.is_none_or(|s| s.version != b.version()))
                }) {
                    let _ = ned_core::redisplay::shot::snapshot_now(cx);
                }
                sched::refresh(cx, b);
            });
        }

        fn hold(&self, full: bool, chunks: bool) {
            self.update(|cx| {
                sched::hold(
                    cx,
                    HoldFlags {
                        full,
                        chunks,
                        checkpoints: false,
                    },
                )
            });
        }

        fn truncate(&self, truncated: bool) {
            self.update(|cx| {
                let option = cx
                    .editor()
                    .reg
                    .options
                    .id("ui.truncate_lines")
                    .expect("the option");
                store::set_now(
                    cx,
                    SetRequest {
                        option,
                        scope: OptScope::Global,
                        value: Some(Value::Bool(truncated)),
                        source: Source::Session,
                    },
                )
                .expect("set");
            });
        }

        fn stats(&self) -> FontifyStats {
            self.read(fontify::stats)
        }

        fn len(&self, b: BufferId) -> usize {
            self.read(|ed| ed.buffers.get(b).map_or(0, |b| b.text().len()))
        }

        async fn until(&self, what: &str, done: impl Fn(&Editor) -> bool) {
            let started = Instant::now();
            while !self.read(&done) {
                assert!(
                    started.elapsed() < Duration::from_secs(120),
                    "timed out waiting for {what}"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        async fn settle(&self, b: BufferId, what: &str, done: impl Fn(&Editor) -> bool) {
            let started = Instant::now();
            loop {
                self.refresh(b);
                if self.read(&done) {
                    return;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(120),
                    "timed out waiting for {what}: {:?}",
                    self.stats()
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    fn chunks_of(ed: &Editor, b: BufferId, kind: fn(ChunkKind) -> bool) -> usize {
        state(ed, b).map_or(0, |s| s.chunks().iter().filter(|c| kind(c.kind())).count())
    }

    fn viewport(kind: ChunkKind) -> bool {
        matches!(kind, ChunkKind::Viewport(_))
    }

    fn edit_chunk(kind: ChunkKind) -> bool {
        matches!(kind, ChunkKind::Edit(_))
    }

    fn faces(ed: &Editor, b: BufferId, range: Range<usize>) -> Vec<(Range<usize>, &'static str)> {
        ned_core::syntax::decorator::highlights(ed, b, range)
    }

    #[test]
    fn a_file_on_one_line_gets_a_bounded_viewport_window() {
        let f = Fixture::new();
        LocalSet::new().block_on(&f.rt, async {
            f.prepare("json").await;
            f.prepare("cpp").await;
            f.hold(true, false);
            let (json, cpp) = (
                corpus::one_line_json(5 * 1024 * 1024),
                corpus::one_line_cpp_array(5 * 1024 * 1024),
            );
            for truncated in [false, true] {
                f.truncate(truncated);
                for (name, text, mode, face) in [
                    ("min.json", &json, "json", "syntax-number"),
                    ("table.cpp", &cpp, "cpp", "syntax-number"),
                ] {
                    let before = f.stats();
                    let b = f.shown(name, text, mode, 0);
                    f.settle(b, "the viewport chunk", |ed| chunks_of(ed, b, viewport) == 1)
                        .await;
                    let stats = f.stats();
                    let window = stats.chunk_window_bytes - before.chunk_window_bytes;
                    // The fixture's viewport fits 40 rows of 80 cells.
                    // Allow 4 bytes per cell plus 32 KiB for margins and the cap.
                    assert!(
                        window as usize <= 40 * 80 * 4 + 32 * 1024,
                        "{name} (truncated: {truncated}): a window of {window} bytes"
                    );
                    let painted = f.read(|ed| faces(ed, b, 0..2_048));
                    assert!(
                        painted.iter().any(|(_, f)| *f == face),
                        "{name} (truncated: {truncated}): {painted:?}"
                    );
                }
            }
        });
    }

    #[test]
    fn a_barrier_reports_an_edit_during_its_wait_and_wakes_on_kill() {
        let f = Fixture::new();
        LocalSet::new().block_on(&f.rt, async {
            f.prepare("rust").await;
            f.hold(true, true);
            let b = f.shown("main.rs", "fn f() {}", "rust", 0);
            let mut fresh = std::pin::pin!(await_fresh(&f.core, b));
            assert!(futures_util::poll!(&mut fresh).is_pending());
            f.edit(b, &[(0..0, "// test\n")]);
            let current = f.read(|ed| ed.buffers.get(b).expect("file").version());
            f.clock.advance(Duration::from_secs(1));
            assert_eq!(fresh.await.expect("timeout"), current);
            let mut tree = std::pin::pin!(await_tree(&f.core, b));
            assert!(futures_util::poll!(&mut tree).is_pending());
            f.update(|cx| cx.editor().kill_buffer(b));
            assert!(matches!(
                futures_util::poll!(&mut tree),
                std::task::Poll::Ready(Err(_))
            ));
        });
    }

    #[test]
    fn truncated_json_keeps_more_visible_rows_than_cached_trees() {
        let f = Fixture::new();
        LocalSet::new().block_on(&f.rt, async {
            f.prepare("json").await;
            f.hold(true, false);
            f.truncate(true);
            whole_tree_limit(&f, 0);
            let row = format!("[{}0]", "1,".repeat(512 * 1024));
            let source = format!("[{}]", [row.as_str(); MAX_CHUNKS + 1].join(",\n"));
            let b = f.shown("arrays.json", &source, "json", 0);
            let starts: Vec<_> = (0..=MAX_CHUNKS).map(|n| n * (row.len() + 2) + 1).collect();
            f.settle(b, "all visible rows and their checkpoints", |ed| {
                let stats = fontify::stats(ed);
                // Each row can have a first guess and a replacement once its context is known.
                assert!(stats.chunk_requests <= 2 * starts.len() as u64, "{stats:?}");
                stats.builds_landed > 0
                    && stats.chunks_landed == stats.chunk_requests
                    && starts.iter().all(|&at| faces(ed, b, at..at + 2).len() >= 2)
            })
            .await;
            let count = f.stats().chunk_requests;
            for _ in 0..10 {
                f.refresh(b);
                tokio::task::yield_now().await;
            }
            assert_eq!(f.stats().chunk_requests, count);
            let wait = await_first_highlight(&f.core, Duration::from_secs(5));
            assert!(
                futures_util::poll!(std::pin::pin!(wait)).is_ready(),
                "all visible rows already have colour"
            );
            let view = f.window();
            f.read(|ed| {
                assert!(state(ed, b).unwrap().chunks().len() <= MAX_CHUNKS);
                for at in starts {
                    let visible = ed.views[view]
                        .shown
                        .iter()
                        .find(|r| r.contains(&at))
                        .expect("row visible");
                    let spans = faces(ed, b, at..visible.end);
                    for pos in at..visible.end {
                        let face = match source.as_bytes()[pos] {
                            b'[' => "syntax-bracket",
                            b'1' => "syntax-number",
                            _ => continue,
                        };
                        assert!(
                            spans.iter().any(|(r, f)| r.contains(&pos) && *f == face),
                            "{face} at {pos}"
                        );
                    }
                }
            });
        });
    }

    #[test]
    fn the_newest_viewport_request_wins_and_cancels_the_one_in_flight() {
        let f = Fixture::new();
        LocalSet::new().block_on(&f.rt, async {
            f.prepare("cpp").await;
            f.hold(true, true);
            let text = corpus::cpp_corpus(600_000);
            let b = f.shown("corpus.cpp", &text, "cpp", 2_000);
            // Wait for the initial checkpoints so the request is in flight before scrolling.
            f.settle(b, "the first request", |ed| {
                fontify::stats(ed).chunk_requests == 1
            })
            .await;
            f.scroll(9_000);
            f.refresh(b);
            let stats = f.stats();
            assert_eq!(stats.chunk_requests, 2, "the scrolled view asks again: {stats:?}");
            assert_eq!(stats.chunks_cancelled, 1, "the first request went: {stats:?}");
            f.hold(true, false);
            f.settle(b, "the newest chunk", |ed| chunks_of(ed, b, viewport) >= 1)
                .await;
            assert_eq!(
                f.read(|ed| chunks_of(ed, b, viewport)),
                1,
                "the cancelled one never lands"
            );
            let first = f.read(|ed| state(ed, b).expect("s").chunks()[0].trusted_now());
            let line = f.read(|ed| ed.buffers.get(b).expect("b").text().line_range(9_000).start);
            assert!(
                first.contains(&line),
                "the chunk of the scrolled view: {first:?} {line}"
            );
        });
    }

    #[test]
    fn edit_windows_share_their_budget_after_a_thousand_cursor_edit_and_a_replace_all() {
        let f = Fixture::new();
        LocalSet::new().block_on(&f.rt, async {
            f.prepare("cpp").await;
            f.hold(true, false);
            let text = corpus::cpp_corpus(10 * 1024 * 1024);
            let b = f.shown("big.cpp", &text, "cpp", 0);
            f.settle(b, "the viewport chunk", |ed| chunks_of(ed, b, viewport) == 1)
                .await;
            let edits: Vec<(Range<usize>, &str)> = (0..1_000)
                .map(|i| {
                    let at = text.floor_char_boundary(i * 10_240);
                    (at..at, "x")
                })
                .collect();
            let before = f.stats().chunk_window_bytes;
            f.edit(b, &edits);
            f.refresh(b);
            let spent = f.stats().chunk_window_bytes - before;
            assert!(
                spent as usize <= EDIT_BUDGET,
                "{spent} bytes of edit windows for one view"
            );
            let source = f.read(|ed| ed.buffers.get(b).expect("b").text().rope().to_string());
            let all: Vec<(Range<usize>, &str)> = source
                .match_indices("int ")
                .map(|(i, m)| (i..i + m.len(), "long "))
                .collect();
            assert!(all.len() > 10_000);
            let before = f.stats().chunk_window_bytes;
            f.edit(b, &all);
            f.refresh(b);
            let spent = f.stats().chunk_window_bytes - before;
            assert!(
                spent as usize <= EDIT_BUDGET,
                "{spent} bytes of edit windows after a replace-all"
            );
            f.settle(b, "the edit chunks", |ed| {
                state(ed, b).is_some_and(|s| s.chunks().iter().any(|c| edit_chunk(c.kind())))
                    || fontify::stats(ed).chunks_rejected > 0
            })
            .await;
        });
    }

    #[test]
    fn a_long_first_parse_lands_after_hundreds_of_commits_and_cursor_sessions_and_the_next_stays_incremental()
    {
        let f = Fixture::new();
        LocalSet::new().block_on(&f.rt, async {
            f.prepare("cpp").await;
            let text = corpus::cpp_corpus(200_000);
            let b = f.shown("first.cpp", &text, "cpp", 0);
            f.hold(true, false);
            f.refresh(b);
            f.until("the first parse", |ed| state(ed, b).is_some_and(|s| s.parsing()))
                .await;
            // 300 commits exceed the change log's capacity. Each cursor then types after its last key.
            for i in 0..300 {
                f.edit(b, &[(i..i, "k")]);
                f.update(|cx| sched::sync(cx.editor(), b));
            }
            for key in 0..5 {
                let len = f.len(b);
                let cursors: Vec<(Range<usize>, &str)> = (0..1_000)
                    .map(|i| {
                        let at = (400 + i * (150 + key) + key).min(len);
                        (at..at, "z")
                    })
                    .collect();
                f.edit(b, &cursors);
                f.update(|cx| sched::sync(cx.editor(), b));
            }
            f.hold(false, false);
            f.until("the landing", |ed| fontify::stats(ed).full_landed == 1)
                .await;
            assert!(
                f.read(|ed| state(ed, b).expect("s").tree().is_some()),
                "the first tree is adopted"
            );
            for session in 0..20 {
                let len = f.len(b);
                let cursors: Vec<(Range<usize>, &str)> = (0..1_000)
                    .map(|i| {
                        let at = (i * 150 + session).min(len);
                        (at..at, "y")
                    })
                    .collect();
                f.edit(b, &cursors);
            }
            let v = await_fresh(&f.core, b).await.expect("a tree");
            f.update(|cx| sched::refresh_waiting(cx, b));
            f.until("the next landing", |ed| {
                state(ed, b).is_some_and(|s| s.is_fresh(v))
            })
            .await;
            let stats = f.stats();
            assert!(
                stats.full_incremental >= 1,
                "the parse after them reused the tree: {stats:?}"
            );
        });
    }

    #[test]
    fn a_view_across_a_long_comment_needs_only_one_parse_of_the_code_after_it() {
        let f = Fixture::new();
        LocalSet::new().block_on(&f.rt, async {
            f.prepare("c").await;
            whole_tree_limit(&f, 0);
            let comment = format!("/*\n{}*/", "a line of prose\n".repeat(4_000));
            let text = format!("{comment}\n{}", "int x;\n".repeat(100));
            let b = f.shown("comment.c", &text, "c", 3_998);
            f.settle(b, "the code after the comment", |ed| {
                chunks_of(ed, b, viewport) == 1
            })
            .await;
            let trusted = f.read(|ed| state(ed, b).expect("syntax").chunks()[0].trusted_now());
            assert_eq!(trusted.start, comment.len());
            f.refresh(b);
            assert_eq!(f.stats().chunk_requests, 1);
            f.scroll(3_996);
            f.refresh(b);
            assert_eq!(f.stats().chunk_requests, 2);
        });
    }

    #[test]
    fn line_boundary_edits_need_only_one_chunk_each() {
        let f = Fixture::new();
        LocalSet::new().block_on(&f.rt, async {
            f.prepare("c").await;
            // Keep the viewport tree in place while individual lines get edit chunks.
            whole_tree_limit(&f, 0);
            let text = "int x;\nint y;\nint z;;";
            let b = f.shown("indent.c", text, "c", 0);
            f.settle(b, "the viewport chunk", |ed| chunks_of(ed, b, viewport) == 1)
                .await;
            let at = "int x;\n".len();
            let end = text.len();
            for edit in [(at..at, "    "), (at..at + 4, ""), (end - 1..end, "")] {
                let before = f.stats();
                f.edit(b, &[edit]);
                f.refresh(b);
                assert_eq!(f.stats().chunk_requests, before.chunk_requests + 1);
                f.until("the edited line", |ed| {
                    fontify::stats(ed).chunks_landed > before.chunks_landed
                })
                .await;
                f.refresh(b);
                assert_eq!(
                    f.stats().chunk_requests,
                    before.chunk_requests + 1,
                    "the line is already covered"
                );
            }
            // Deleting the last line leaves no bytes for an edit chunk to paint.
            let before = f.stats().chunk_requests;
            f.edit(b, &[(text.find("int z").expect("last line")..end - 1, "")]);
            f.refresh(b);
            assert_eq!(f.stats().chunk_requests, before);
        });
    }

    fn whole_tree_limit(f: &Fixture, limit: i64) {
        f.update(|cx| {
            let option = cx
                .editor()
                .reg
                .options
                .id("syntax.whole_tree_max_bytes")
                .expect("the option");
            let request = SetRequest {
                option,
                scope: OptScope::Global,
                value: Some(Value::Int(limit)),
                source: Source::Session,
            };
            store::set_now(cx, request).expect("set");
        });
    }

    /// Count blocking waits, excluding only time spent waiting for the OS to schedule this thread.
    #[track_caller]
    fn timed_refresh(f: &Fixture, b: BufferId) {
        let synthetic = f.stats().synthetic;
        let queued = thread_run_queue_time();
        let watch = Stopwatch::start();
        f.refresh(b);
        let elapsed = watch.wall();
        let took = watch.busy();
        let preempted = thread_run_queue_time()
            .zip(queued)
            .map_or(Duration::ZERO, |(end, start)| end.saturating_sub(start));
        let latency = elapsed.saturating_sub(preempted);
        assert_eq!(
            f.stats().synthetic,
            synthetic,
            "reconstructing the change from the two texts copies the paste"
        );
        assert!(took < StallOracle::apply_limit(), "the refresh took {took:?}");
        assert!(
            latency < Duration::from_millis(40),
            "refresh latency: {latency:?} ({elapsed:?} elapsed, {preempted:?} queued, {took:?} CPU)"
        );
    }

    /// The extra permit blocks the interactive reserve. The watchdog releases all permits
    /// if a refresh waits for a worker.
    #[expect(clippy::disallowed_methods, reason = "only the watchdog waits on the channel")]
    async fn refresh_after_paste(f: &Fixture, b: BufferId, check_first: impl FnOnce()) {
        let cpu = &f.core.services().cpu;
        let budget = cpu.budget();
        let permits: Vec<_> = (0..=budget.size())
            .map(|_| budget.acquire(Prio::Interactive))
            .collect();
        let (done, returned) = std::sync::mpsc::channel();
        let watchdog = tokio::task::spawn_blocking(move || {
            let result = returned.recv_timeout(Duration::from_secs(5));
            drop(permits);
            result
        });

        timed_refresh(f, b);
        check_first();
        // The first refresh spawns local tasks. Let them submit their work to the blocked pool.
        f.until("queued syntax work", |_| !cpu.is_idle()).await;
        for _ in 0..3 {
            timed_refresh(f, b);
        }
        let _ = done.send(());
        watchdog
            .await
            .expect("watchdog ran")
            .expect("refresh waited for a parser worker");
    }

    #[test]
    fn a_paste_too_large_to_compose_costs_the_chunk_trees_not_the_core() {
        let f = Fixture::new();
        LocalSet::new().block_on(&f.rt, async {
            f.prepare("c").await;
            whole_tree_limit(&f, 1024);
            let line = "int x = f(1, 2); /* a line of a large file */\n";
            let text = line.repeat(50_000);
            let b = f.shown("chunked.c", &text, "c", 0);
            f.settle(b, "the viewport chunk", |ed| chunks_of(ed, b, viewport) == 1)
                .await;
            let end = text.len();
            f.edit(
                b,
                &[(end..end, line.repeat(2 * 1024 * 1024 / line.len()).as_str())],
            );
            let requests = f.stats().chunk_requests;
            refresh_after_paste(&f, b, || {
                assert_eq!(f.read(|ed| chunks_of(ed, b, viewport)), 0, "the chunk went");
                assert!(f.stats().chunk_requests > requests, "a fresh chunk was requested");
            })
            .await;
            f.settle(b, "a new viewport chunk", |ed| chunks_of(ed, b, viewport) == 1)
                .await;
            let painted = f.read(|ed| faces(ed, b, 0..200));
            assert!(
                painted.iter().any(|(_, face)| *face == "syntax-type"),
                "{painted:?}"
            );
        });
    }
}
