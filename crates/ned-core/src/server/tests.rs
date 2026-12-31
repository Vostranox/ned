// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;
use ned_base::{CpuPool, FrameId, InterruptState, ManualClock, PoolConfig};
use ned_display::{ClipboardClient, DisplayEvent, MetricsTable, RouteEpoch, Snapshot, publish_channel};
use ned_platform::fs::LocalVfs;
use ned_platform::proc::NullInspector;
use ned_platform::watch::WatchHub;
use ned_proc::{EnvPolicy, Jobs};
use ned_store::StoreService;
use tokio::runtime::Runtime;

use super::*;
use crate::AsyncCx;
use crate::command::args::Args;
use crate::command::def::CmdResult;
use crate::command::invocation::{Invocation, InvokeOrigin, Prefix};
use crate::option::store::{SetRequest, set_now};
use crate::option::{OptScope, Source};
use crate::registry::OwnerClass;
use crate::runtime::{ServiceLane, ServiceMsg, Services, UiWaker, service_lane};
use crate::value::Value;
use ned_base::InvocationId;

const IO_WORKERS: usize = 1;

pub(crate) struct Held {
    _release: Vec<std::sync::mpsc::Sender<()>>,
    // A job whose future is gone would be skipped, so the futures stay until the jobs are released.
    _jobs: Vec<futures_util::future::LocalBoxFuture<'static, Result<(), ned_base::Cancelled>>>,
}

pub(crate) struct TestCore {
    pub(crate) core: AsyncCx,
    pub(crate) rt: Runtime,
    lane: std::cell::RefCell<ServiceLane>,
}

impl TestCore {
    pub(crate) fn new() -> TestCore {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let (core_tx, lane) = service_lane();
        let (publisher, _subscriber) = publish_channel(Snapshot::default(), Arc::new(|| {}), Arc::new(|| {}));
        let cpu = CpuPool::new(PoolConfig {
            cpu_permits: 1,
            io_workers: IO_WORKERS,
        });
        let route = RouteEpoch::new();
        let services = Services {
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
            fonts: std::sync::Arc::new(crate::runtime::NoFonts),
            publisher,
            metrics: Arc::new(ArcSwap::from_pointee(MetricsTable::fixed(8, 20, 15))),
            route: route.clone(),
        };
        let mut editor = Editor::new(route);
        let unit = editor.units.open("ned-core");
        crate::install(&mut Registrar::new(&mut editor, unit, OwnerClass::Base)).expect("the core registers");
        editor.start(PathBuf::from("/"), (640, 480), 1.0);
        TestCore {
            core: AsyncCx::new(editor, services),
            rt,
            lane: std::cell::RefCell::new(lane),
        }
    }

    pub(crate) fn update<R>(&self, f: impl FnOnce(&mut Cx<'_>) -> R) -> R {
        self.core.update(f).expect("the core is free")
    }

    pub(crate) fn drain(&self) {
        loop {
            let queued = self.lane.borrow_mut().try_recv();
            match queued {
                Some(ServiceMsg::Apply(apply)) => self.update(apply.f),
                Some(_) => {}
                None => return,
            }
        }
    }

    pub(crate) fn read<R>(&self, f: impl FnOnce(&Editor) -> R) -> R {
        self.core.read(|r| f(r.editor())).expect("the core is free")
    }

    /// Block this lane's workers so the queued job cannot finish before the next poll.
    #[expect(
        clippy::disallowed_methods,
        reason = "only the pool's workers wait on the channels"
    )]
    pub(crate) fn hold(&self, prio: ned_base::Prio) -> Held {
        let cpu = &self.core.services().cpu;
        let workers = match prio {
            ned_base::Prio::Interactive => cpu.budget().size() + 1,
            ned_base::Prio::Background => cpu.budget().size(),
            ned_base::Prio::Io => IO_WORKERS,
        };
        let mut held = Held {
            _release: Vec::new(),
            _jobs: Vec::new(),
        };
        for _ in 0..workers {
            let (release, hold) = std::sync::mpsc::channel();
            held._release.push(release);
            held._jobs.push(Box::pin(cpu.run(
                prio,
                ned_base::CancelToken::never(),
                move |_| {
                    let _ = hold.recv();
                },
            )));
        }
        held
    }

    fn first(&self) -> FrameId {
        self.read(|ed| ed.frames.keys().next().expect("the startup frame"))
    }

    fn use_window_sink(&self) {
        self.update(|cx| {
            cx.editor()
                .ext
                .insert(crate::view::frame::WindowSink(Arc::new(|_| {})));
        });
    }

    fn drop_down(&self) -> FrameId {
        self.update(|cx| {
            let frame = open_new_frame(cx, Frontend::Gui, None).expect("a display");
            let option = cx.editor().reg.options.id("frame.class").expect("defined");
            let request = SetRequest {
                option,
                scope: OptScope::Frame(frame),
                value: Some(Value::Str(Arc::from("com.local.quake"))),
                source: Source::Session,
            };
            set_now(cx, request).expect("a string option");
            frame
        })
    }

    fn command(&self, run: SyncRun, frame: FrameId) -> CmdResult {
        self.update(|cx| {
            let ed = cx.editor();
            let view = ed.frames[frame].tab().expect("a tab").selected;
            let inv = Invocation {
                id: InvocationId::default(),
                command: ned_base::CommandId(0),
                frame,
                view,
                buffer: ed.views[view].buffer,
                prompt: None,
                prefix: Prefix::None,
                keys: ned_display::KeySeq::Keys(Default::default()),
                origin: InvokeOrigin::MetaX,
                last: None,
                shift_translated: false,
                cancel: ned_base::CancelToken::never(),
                press: None,
                typed: false,
            };
            run(cx, &inv, &Args::default())
        })
    }
}

type SyncRun = fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult;

#[test]
fn a_forced_exit_never_confirms_a_pending_recovery() {
    let t = TestCore::new();
    let requests = Rc::new(std::cell::Cell::new(0));
    let count = Rc::clone(&requests);
    t.update(|cx| {
        cx.editor()
            .ext
            .insert(EndRequest(Rc::new(move |cx, how| match how {
                End::Exit(_) => count.set(count.get() + 1),
                End::Unasked(_) => decide_end(cx),
                _ => panic!("unexpected end"),
            })));
    });
    let replies = [t.update(ask_exit).unwrap(), t.update(ask_exit).unwrap()];
    assert_eq!(requests.get(), 1, "both calls wait for the same copies");
    t.update(|cx| assert!(end(cx, End::Unasked("SIGTERM"))));
    for mut reply in replies {
        assert!(matches!(reply.try_recv().unwrap(), Err(CmdError::User(_))));
    }
    assert!(
        t.update(ask_exit).is_err(),
        "a late call cannot confirm it either"
    );
    t.update(|cx| finish_exit(cx, |_| panic!("already ended")));
}

#[test]
fn a_late_window_failure_leaves_the_parked_layout_intact() {
    let t = TestCore::new();
    t.set_option("server.persistent", Value::Bool(true)).unwrap();
    let drop_down = t.drop_down();
    let first = t.first();
    t.use_window_sink();
    t.update(|cx| {
        let main = open_new_frame(cx, Frontend::Gui, None).expect("main");
        discard(cx, first);
        let mut reply = wait_for_window(cx.editor(), main).expect("opening");
        assert_eq!(close_frame(cx, main), Ok(Closed::Parked));
        assert!(reply.try_recv().expect("cancelled").is_err());
        window_result(cx, main, 0, Err("late failure".into()));
        assert_eq!(parked(cx.editor()), Some(main));
        assert_eq!(attached(cx.editor()), [drop_down]);
    });
}

#[test]
fn reopening_without_an_intervening_snapshot_needs_a_fresh_window_reply() {
    let t = TestCore::new();
    t.use_window_sink();
    t.update(|cx| {
        let mut display = crate::redisplay::Redisplay::new();
        let mut draw = |cx: &mut Cx<'_>| {
            let snap = display
                .run(cx, ned_display::Urgency::Background)
                .expect("published");
            snap.frames[0].window.attachment
        };
        let old = draw(cx);
        let frame = current(cx.editor()).unwrap();
        assert!(window_ready(cx.editor(), frame));
        assert!(park(cx, frame));
        assert!(!window_ready(cx.editor(), frame));
        assert_eq!(open_frame(cx, Frontend::Gui, None).unwrap(), frame);
        assert!(!window_ready(cx.editor(), frame));
        let mut reply = wait_for_window(cx.editor(), frame).unwrap();
        let new = draw(cx);
        assert_ne!(new, old);
        window_result(cx, frame, old, Ok(()));
        window_result(cx, frame, old, Err("late failure".into()));
        assert!(reply.try_recv().is_err());
        assert!(!window_ready(cx.editor(), frame));
        window_result(cx, frame, new, Ok(()));
        assert!(window_ready(cx.editor(), frame));
        reply.try_recv().unwrap().expect("ready");
    });
}

#[test]
fn deleting_the_last_frame_showing_a_preview_releases_its_undo_pin() {
    use crate::buffer::BufferSpec;
    use crate::edit::commit::commit_buffer;
    use crate::view::ops::OnHidden;
    use ned_text::{HistoryPolicy, NodeIx, UndoLimits, UndoTree};

    let t = TestCore::new();
    t.update(|cx| {
        let ed = cx.editor();
        let source = ed.test_invocation(ned_base::CommandId(0)).buffer;
        let history = ed.buffers.get_mut(source).unwrap().history_mut();
        *history = UndoTree::new(
            HistoryPolicy::Record,
            UndoLimits {
                max_bytes: 1000,
                ..UndoLimits::default()
            },
        );
        let pin = history.pin_current();
        let origin = *pin;
        let tree = ed.create_buffer(BufferSpec::scratch("preview"));
        let preview = ed.buffers.get_mut(tree).unwrap();
        preview.ext.insert(pin);
        preview.ext.insert(OnHidden(|b| {
            b.ext.remove::<Arc<NodeIx>>();
        }));
        let frame = open_new_frame(cx, Frontend::Gui, Some(tree)).unwrap();
        assert_eq!(close_frame(cx, frame), Ok(Closed::Deleted));
        let preview = cx.editor().buffers.get(tree).unwrap();
        assert!(preview.ext.get::<Arc<NodeIx>>().is_none());
        for _ in 0..2 {
            cx.edit(source).unwrap().insert(0, &"x".repeat(2000)).unwrap();
            commit_buffer(cx, source);
        }
        let history = cx.editor().buffers.get(source).unwrap().history();
        assert!(!history.contains(origin));
    });
}

#[test]
fn deleting_a_frame_answers_its_parked_prompt() {
    use crate::prompt::buffer::{Kind, Opening, Reply, open};
    use crate::prompt::{Asker, launch};

    let t = TestCore::new();
    t.update(|cx| {
        let frame = open_new_frame(cx, Frontend::Gui, None).unwrap();
        let asker = Asker::focused(cx.editor(), CancelToken::never()).unwrap();
        let opening = Opening::new(Kind::Text, "Name: ", PathBuf::new());
        let (id, mut reply) = open(cx, &asker, opening, None).unwrap();
        launch::park(cx.editor(), id);
        assert_eq!(close_frame(cx, frame), Ok(Closed::Deleted));
        assert!(matches!(reply.try_recv(), Ok(Reply::Done(Err(CmdError::Quit)))));
        assert!(!cx.editor().prompts.contains_key(id));
    });
}

#[test]
fn exiting_a_separate_terminal_preserves_the_parked_workspace() {
    let t = TestCore::new();
    t.set_option("server.persistent", Value::Bool(true)).unwrap();
    let main = t.first();
    t.update(|cx| {
        assert_eq!(close_frame(cx, main), Ok(Closed::Parked));
        let buffer = cx.editor().create_buffer(crate::buffer::BufferSpec::log("shell"));
        let frame = open_new_frame(cx, Frontend::Gui, Some(buffer)).unwrap();
        let view = cx.editor().focused_view(frame).unwrap();
        let prepared = crate::term::PreparedTerminal {
            buffer,
            launch: Box::new(|_| Ok(())),
        };
        launch_on_open(cx, frame, view, prepared, CancelToken::detached()).unwrap();
        assert!(terminal_exited(cx, buffer, true).is_none());
        assert!(!cx.editor().frames.contains_key(frame));
        assert_eq!(parked(cx.editor()), Some(main));
        assert_eq!(open_frame(cx, Frontend::Gui, None).unwrap(), main);
    });
}

#[test]
fn quick_shell_exit_waits_for_active_and_parked_prompts() {
    use crate::prompt::buffer::{self, Kind, Opening};
    use crate::prompt::{Asker, launch};

    for parked in [false, true] {
        let t = TestCore::new();
        let _started = t.noted_starter();
        t.update(|cx| {
            quick_toggle(cx).unwrap();
            let frame = quick_frame(cx.editor()).unwrap();
            let view = cx.editor().focused_view(frame).unwrap();
            let terminal = cx.editor().views[view].buffer;
            let asker = Asker::focused(cx.editor(), CancelToken::never()).unwrap();
            let opening = Opening::new(Kind::Text, "Name: ", PathBuf::new());
            let (id, _reply) = buffer::open(cx, &asker, opening, None).unwrap();
            buffer::set_input(cx, id, "draft").unwrap();
            if parked {
                launch::park(cx.editor(), id);
            }
            let mut closed = terminal_exited(cx, terminal, true).expect("wait for prompt");
            assert_eq!(buffer::input(cx.editor(), id).as_deref(), Some("draft"));
            assert_eq!(quick_frame(cx.editor()), Some(frame));
            buffer::close(cx, id, None);
            assert!(matches!(
                closed.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
            assert!(terminal_exited(cx, terminal, true).is_none());
            assert_eq!(quick_frame(cx.editor()), None);
        });
    }
}

#[test]
fn a_visit_that_finishes_before_the_native_window_opens_moves_with_its_position() {
    use crate::view::ops;

    let t = TestCore::new();
    let frame = t.first();
    t.use_window_sink();
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        let held = t.hold(ned_base::Prio::Io);
        let source = t.read(|ed| ops::selected(ed, frame)).expect("source");
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml:2");
        let cancel = CancelToken::never();
        let mut visit = std::pin::pin!(crate::files::visit::find_named(&t.core, source, &path, &cancel));
        assert!(futures_util::poll!(&mut visit).is_pending());
        t.command(commands::pop_out, frame).expect("pop out");
        let pending = t
            .read(|ed| ed.frames.keys().find(|id| *id != frame))
            .expect("destination");
        drop(held);
        let buffer = visit.await.expect("file");
        t.update(|cx| window_result(cx, pending, 0, Ok(())));
        t.read(|ed| {
            let moved = &ed.views[ops::selected(ed, pending).expect("moved window")];
            assert_eq!(moved.buffer, buffer);
            assert!(moved.sels.primary().head > 0);
            assert_ne!(ed.views[source].buffer, buffer);
        });
    });
}

#[test]
fn a_moved_read_returns_or_restores_the_destination_window() {
    use crate::files::visit::{LoadTicket, find_shown};
    use crate::view::ops;

    for stop in [true, false] {
        let t = TestCore::new();
        let frame = t.first();
        t.use_window_sink();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let lookup = t.hold(ned_base::Prio::Io);
            let decode = t.hold(ned_base::Prio::Interactive);
            let source = t.read(|ed| ops::selected(ed, frame)).unwrap();
            let previous = t.read(|ed| ed.views[source].buffer);
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
            let cancel = CancelToken::detached();
            let mut visit = std::pin::pin!(find_shown(&t.core, source, &path, &cancel));
            assert!(futures_util::poll!(&mut visit).is_pending());
            t.command(commands::pop_out, frame).unwrap();
            drop(lookup);
            let buffer = std::future::poll_fn(|cx| {
                assert!(visit.as_mut().poll(cx).is_pending());
                t.read(|ed| ed.buffers.visiting(&path))
                    .map_or(std::task::Poll::Pending, std::task::Poll::Ready)
            })
            .await;
            let joined = t.read(|ed| LoadTicket::of(ed, buffer));
            let moved = t.update(|cx| {
                let other = cx.editor().frames.keys().find(|f| *f != frame).unwrap();
                window_result(cx, other, 0, Ok(()));
                ops::selected(cx.editor(), other).unwrap()
            });
            if stop {
                cancel.cancel();
                assert!(matches!(visit.await, Err(CmdError::Cancelled)));
                assert_eq!(t.read(|ed| ed.views[moved].buffer), previous);
                drop(decode);
            } else {
                drop(decode);
                assert_eq!(visit.await.unwrap(), (buffer, moved));
            }
            assert_eq!(joined.wait(true, &CancelToken::never()).await.unwrap(), buffer);
        });
    }
}

#[test]
fn pop_out_while_restoring_moves_the_saved_point_and_scroll() {
    use crate::session::{record, restore};
    use crate::view::ops;
    let t = TestCore::new();
    let mut doc = record::finish(&t.core, t.read(record::capture));
    let page = &mut doc.buffers[0];
    page.kind = "file".to_owned();
    page.name = "Cargo.toml".to_owned();
    page.data = serde_json::json!({"path": PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")});
    let window = doc.frames[0].tabs[0]
        .layout
        .windows_mut()
        .into_iter()
        .next()
        .expect("window");
    window.buffer = page.name.clone();
    window.selections = vec![(140, Some(122)), (180, None)];
    window.top_line = 4;
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        // Hold the file read until its window moves.
        let held = t.hold(ned_base::Prio::Io);
        let frame = t.first();
        let mut load = std::pin::pin!(restore::restore(&t.core, &doc));
        let ready = |ed: &Editor| {
            ed.views.iter().any(|(id, v)| {
                ed.buffers
                    .get(v.buffer)
                    .is_some_and(|b| restore::saved_position(b, id).is_some())
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !t.read(ready) {
                assert!(futures_util::poll!(&mut load).is_pending());
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("window shown before loading completes");
        t.command(commands::pop_out, frame).expect("move window");
        let moved = t
            .read(|ed| ops::selected(ed, current(ed)?))
            .expect("popped window");
        drop(held);
        let outcome = load.await.expect("restore");
        assert!(outcome.failed.is_empty(), "{outcome:?}");
        t.read(|ed| {
            let v = &ed.views[moved];
            assert_eq!(v.sels.primary().head, 140);
            assert_eq!(v.sels.primary().mark, None, "the saved range has no revision");
            assert_eq!(v.sels.len(), 1, "the secondary cursor has no revision either");
            assert_eq!(v.layout.top().block, 4);
        });
    });
}

#[test]
fn late_window_refusal_keeps_the_original_split_or_sole_window() {
    use crate::view::{Dedication, DisplayAction, DisplayParams, display_buffer, ops};
    for split in [false, true] {
        let t = TestCore::new();
        let frame = t.first();
        let (source, buffer, layout) = t.update(|cx| {
            if split {
                let buf = cx
                    .editor()
                    .create_buffer(crate::buffer::BufferSpec::scratch("results"));
                let params = DisplayParams {
                    select: true,
                    dedicated: true,
                    no_other_window: true,
                    ..DisplayParams::PLAIN
                };
                display_buffer(cx, buf, DisplayAction::Below, params).unwrap();
            }
            let ed = cx.editor();
            let source = ops::selected(ed, frame).unwrap();
            (
                source,
                ed.views[source].buffer,
                ed.frames[frame].tabs[0].windows(),
            )
        });
        let check_display = |ed: &Editor| {
            let view = &ed.views[ops::selected(ed, frame).unwrap()];
            assert_eq!(view.buffer, buffer);
            if split {
                assert_eq!(view.made_for, Some(buffer));
                assert_eq!(view.dedicated, Dedication::Weak);
                assert!(view.no_other_window);
            }
        };
        t.use_window_sink();
        let opening = || {
            t.command(commands::pop_out, frame).unwrap();
            t.read(|ed| {
                assert_eq!(current(ed), Some(frame));
                ed.frames.keys().find(|id| *id != frame).unwrap()
            })
        };
        let pending = opening();
        t.update(|cx| window_result(cx, pending, 0, Err("display refused".into())));
        t.read(|ed| {
            assert_eq!(current(ed), Some(frame));
            assert_eq!(ed.frames[frame].tabs[0].windows(), layout);
            assert_eq!(ops::selected(ed, frame), Some(source));
            check_display(ed);
        });
        let pending = opening();
        t.read(|ed| assert_eq!(ed.views[source].buffer, buffer));
        t.update(|cx| window_result(cx, pending, 0, Ok(())));
        t.read(|ed| {
            assert_eq!(current(ed), Some(frame), "ready without focus");
            assert!(!ed.views.get(source).is_some_and(|v| v.buffer == buffer));
            assert_eq!(ed.views[ops::selected(ed, pending).unwrap()].buffer, buffer);
        });
        t.command(commands::pop_in, pending).unwrap();
        t.read(check_display);
        if split {
            t.update(|cx| {
                let ed = cx.editor();
                let returned = ops::selected(ed, frame).unwrap();
                ops::quit(ed, returned).unwrap();
                assert_eq!(ed.frames[frame].tabs[0].windows().len(), 1);
            });
        }
    }
}

#[test]
fn a_screenshot_before_the_first_draw_leaves_the_activation_token_to_it() {
    let t = TestCore::new();
    let second = t.update(|cx| {
        let frame = open_frame(cx, Frontend::Gui, None).expect("a display");
        set_activation_token(cx.editor(), frame, "token-1");
        frame
    });
    let private = t
        .update(crate::redisplay::shot::snapshot_now)
        .expect("a private snapshot");
    let private = private.frames.iter().find(|f| f.id == second).expect("built");
    assert_eq!(private.activation, None);
    let shown = t
        .update(|cx| crate::redisplay::Redisplay::new().run(cx, ned_display::Urgency::Background))
        .expect("the first draw");
    let frame = shown.frames.iter().find(|f| f.id == second).expect("published");
    assert_eq!(frame.activation.as_deref(), Some("token-1"));
}

#[test]
fn without_a_display_neither_reopen_nor_a_quit_opens_a_frame() {
    let t = TestCore::new();
    let first = t.first();
    t.update(|cx| {
        display_event(
            cx,
            DisplayEvent::Missing {
                reason: Arc::from("no WAYLAND_DISPLAY"),
            },
        );
    });
    t.update(reopen);
    let said = t.read(|ed| ed.messages.last().map(|m| m.to_string()));
    assert!(
        said.is_some_and(|m| m.contains("no WAYLAND_DISPLAY") && m.contains("server.restart")),
        "reopen says why no window opens"
    );
    assert_eq!(t.update(asking_frame), None, "the quit ends without questions");
    t.read(|ed| {
        assert!(attached(ed).is_empty());
        assert_eq!(parked(ed), Some(first));
    });
}

struct NotedStarter(std::rc::Rc<std::cell::RefCell<Vec<ned_base::ViewId>>>);

impl crate::term::TermStarter for NotedStarter {
    fn prepare(
        &self,
        cx: &mut Cx<'_>,
        _argv: &[String],
        _dir: &std::path::Path,
        view: ned_base::ViewId,
        _name: Option<&str>,
    ) -> crate::term::PreparedTerminal {
        let noted = Rc::clone(&self.0);
        crate::term::PreparedTerminal {
            buffer: cx.editor().views[view].buffer,
            launch: Box::new(move |_| {
                noted.borrow_mut().push(view);
                Ok(())
            }),
        }
    }
}

impl TestCore {
    pub(crate) fn noted_starter(&self) -> std::rc::Rc<std::cell::RefCell<Vec<ned_base::ViewId>>> {
        let noted = std::rc::Rc::default();
        let starter = NotedStarter(std::rc::Rc::clone(&noted));
        self.update(|cx| cx.editor().reg.hooks.term_starter = Some(std::rc::Rc::new(starter)));
        noted
    }

    pub(super) fn set_option(&self, name: &str, value: Value) -> Result<(), crate::option::OptionError> {
        self.update(|cx| {
            let option = cx.editor().reg.options.id(name).expect("defined");
            set_now(
                cx,
                SetRequest {
                    option,
                    scope: OptScope::Global,
                    value: Some(value),
                    source: Source::Session,
                },
            )
        })
    }
}

#[test]
fn panel_input_queued_after_a_hide_never_reaches_the_editor() {
    use crate::command::{dispatch::Dispatcher, lossage};
    use crate::decor::preedit::Compositions;
    use ned_base::InputSeq;
    use ned_display::{InputEvent, InputOrigin, KeyInput, KeyboardOpts, TextSource, chord_of};

    let t = TestCore::new();
    let main = t.first();
    let started = t.noted_starter();
    t.use_window_sink();
    let mut keys = Dispatcher::new();
    let focus = |frame, focused| InputEvent::Focus { frame, focused };
    let preedit = |seq| InputEvent::Preedit {
        seq: InputSeq(seq),
        text: "に".into(),
        cursor: None,
    };
    let press = |seq| {
        let key = KeyInput::try_spec("x").unwrap().remove(0);
        InputEvent::Key {
            seq: InputSeq(seq),
            chord: chord_of(&key, &KeyboardOpts::default()).unwrap(),
            key,
            interrupt: None,
            bypassed: false,
            origin: InputOrigin::Interactive,
        }
    };
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        keys.input(&t.core, focus(main, false));
        t.update(quick_key_pressed);
        let panel = t.read(quick_frame).unwrap();
        let view = t.read(|ed| ed.focused_view(panel)).unwrap();
        assert_eq!(*started.borrow(), [view]);
        assert!(!t.read(|ed| ed.frames[panel].focused));
        keys.input(&t.core, focus(panel, true));
        keys.input(&t.core, preedit(1));
        assert!(t.read(|ed| Compositions::of(ed, view, 0).is_some()));

        t.update(quick_key_pressed);
        assert_eq!(t.read(current), Some(main), "the editor can take file requests");
        assert!(!t.read(|ed| ed.frames[main].focused));
        keys.input(&t.core, press(2));
        keys.input(&t.core, preedit(3));
        t.read(|ed| {
            let editor = ed.focused_view(main).unwrap();
            assert!(Compositions::of(ed, view, 0).is_none());
            assert!(Compositions::of(ed, editor, 0).is_none());
        });
        keys.input(
            &t.core,
            InputEvent::Text {
                seq: InputSeq(4),
                text: "日本".into(),
                source: TextSource::Ime,
            },
        );
        assert!(t.read(lossage::recent).is_empty());

        keys.input(&t.core, focus(panel, false));
        keys.input(&t.core, focus(main, true));
        keys.input(&t.core, press(5));
        assert_eq!(t.read(lossage::recent).len(), 1);
    });
}

/// On macOS, raising the hidden panel would give it keyboard focus.
#[test]
fn frame_other_skips_the_hidden_quick_terminal() {
    let t = TestCore::new();
    let main = t.first();
    let _started = t.noted_starter();
    t.update(quick_toggle).expect("made");
    t.update(quick_toggle).expect("hidden");
    let quick = t.read(quick_frame).expect("its frame");
    assert_eq!(t.update(|cx| close_frame(cx, main)), Err(CloseError::Sole));
    let raised = t.read(|ed| ed.frames[quick].raise);
    let result = t.command(commands::other, main);
    assert!(result.is_err(), "no other frame is shown: {result:?}");
    assert_eq!(t.read(|ed| ed.frames[quick].raise), raised, "not raised");
    t.update(quick_toggle).expect("shown");
    t.command(commands::other, quick)
        .expect("the shown quick terminal steps to the main window");
}

#[test]
fn losing_the_main_window_keeps_the_quick_terminal_even_in_bare_mode() {
    let t = TestCore::new();
    let main = t.first();
    let _started = t.noted_starter();
    t.update(quick_toggle).expect("made");
    let panel = t.read(quick_frame).unwrap();
    t.update(|cx| {
        cx.editor().ext.insert(crate::editor::StartupInfo {
            bare: true,
            safe: false,
        });
        assert!(window_lost(cx, main));
        assert_eq!(parked(cx.editor()), Some(main));
        assert_eq!(current(cx.editor()), Some(panel));
    });
}

#[test]
fn the_quick_terminals_key_is_one_chord_and_reaches_the_windows() {
    use crate::view::frame::{WindowParam, WindowSink};
    let t = TestCore::new();
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&sent);
    t.update(|cx| {
        cx.editor().ext.insert(WindowSink(Arc::new(move |param| {
            if let WindowParam::QuickTerminalKey(key) = param {
                sink.lock().expect("unpoisoned").push(key.map(|k| k.to_string()));
            }
        })));
    });
    t.set_option("quick_terminal.key", Value::from("s-`"))
        .expect("one chord");
    t.set_option("quick_terminal.key", Value::from("C-x C-f"))
        .expect("a key description");
    let key = t.read(|ed| crate::option::opt(ed, QUICK_TERMINAL_KEY, Default::default(), Default::default()));
    assert_eq!(key.as_deref(), Some("s-`"), "two chords refused by the applier");
    assert!(
        t.set_option("quick_terminal.key", Value::from("")).is_err(),
        "no chord"
    );
    t.set_option("quick_terminal.key", Value::Nil).expect("none");
    assert_eq!(*sent.lock().expect("unpoisoned"), [Some("s-`".to_owned()), None]);
    let offered = t.read(|ed| {
        let id = ed
            .reg
            .commands
            .id(quick::TOGGLE)
            .expect("the quick terminal command");
        ed.reg.commands.get(id).expect("registered").offered()
    });
    assert_eq!(offered, ned_platform::quick::SUPPORTED);
    assert!(t.update(quick_toggle).is_err(), "no terminals in this core");
}

#[test]
fn a_reopened_window_waits_for_native_focus_even_if_it_had_focus_at_exit() {
    use crate::session::{record, restore};

    let t = TestCore::new();
    t.drop_down();
    let doc = record::finish(&t.core, t.read(record::capture));
    let fresh = TestCore::new();
    let main = fresh.first();
    fresh.use_window_sink();
    fresh.update(|cx| restore::reopen_frames(cx.editor()));
    tokio::task::LocalSet::new()
        .block_on(&fresh.rt, restore::restore(&fresh.core, &doc))
        .expect("restored");
    fresh.read(|ed| {
        assert_eq!(attached(ed).len(), 2);
        assert_eq!(current(ed), Some(main));
    });
}

#[test]
fn a_restore_lets_a_queued_frame_request_go_first() {
    use crate::session::{record, restore};

    let t = TestCore::new();
    t.update(|cx| open_new_frame(cx, Frontend::Gui, None))
        .expect("a second frame");
    let capture = t.read(record::capture);
    let doc = record::finish(&t.core, capture);

    let mut fresh = TestCore::new();
    fresh.update(|cx| restore::reopen_frames(cx.editor()));
    let asked = fresh.core.services().core.frame_request("test frame.new", |cx| {
        open_new_frame(cx, Frontend::Gui, None).ok()
    });
    let TestCore { core, rt, lane } = &mut fresh;
    let frame = tokio::task::LocalSet::new().block_on(rt, async {
        let mut restoring = std::pin::pin!(restore::restore(core, &doc));
        for _ in 0..3 {
            assert!(futures_util::poll!(&mut restoring).is_pending());
            tokio::task::yield_now().await;
        }
        let frames = core.read(|r| r.editor().frames.len()).expect("free");
        assert_eq!(frames, 1, "the restore waits for the request");
        let Some(ServiceMsg::Apply(request)) = lane.get_mut().try_recv() else {
            panic!("the queued request");
        };
        core.update(|cx| (request.f)(cx)).expect("free");
        restoring.await.expect("restored");
        asked.await.expect("served").expect("a frame")
    });
    fresh.read(|ed| assert!(ed.frames.contains_key(frame), "the client keeps its frame"));
}
