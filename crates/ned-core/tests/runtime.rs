// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::cell::Cell;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use common::TestCore;
use futures_util::future::BoxFuture;
use ned_base::trace::panic_message;
use ned_base::{CancelToken, CpuPool, PoolConfig, Prio};
use ned_core::cx::Cx;
use ned_core::files::FileBinding;
use ned_core::files::save::{Saved, save};
use ned_core::runtime::core_loop::MAX_SELF_WAKES;
use ned_core::runtime::{CoreLoop, Progress, PublishedViews, StreamStep};
use ned_display::input_lane;
use ned_platform::fs::{Bytes, DirEntry, How, SaveRequest, SavedFile, Stat, Vfs};
use tokio::sync::{Notify, Semaphore};
use tokio::task::LocalSet;

#[test]
fn a_panicking_stream_origin_does_not_keep_the_loop_busy() {
    struct Broken;
    impl StreamStep for Broken {
        fn id(&self) -> u64 {
            1
        }
        fn origin(&self) -> &'static str {
            panic!("origin")
        }
        fn step(&mut self, _: &mut Cx<'_>) -> Progress {
            unreachable!()
        }
        fn is_idle(&self) -> bool {
            false
        }
        fn is_finished(&self) -> bool {
            false
        }
    }
    common::with_loop(TestCore::new(), async |core| {
        core.update(|cx| cx.attach_stream(Broken)).expect("attach");
        core.services().core.call("after", |_| ()).await.expect("live");
        assert!(core.activity().streams_idle);
    });
}

struct Endless {
    id: u64,
    steps: Rc<Cell<u32>>,
}

impl StreamStep for Endless {
    fn id(&self) -> u64 {
        self.id
    }

    fn origin(&self) -> &'static str {
        "endless"
    }

    fn step(&mut self, _cx: &mut Cx<'_>) -> Progress {
        self.steps.set(self.steps.get() + 1);
        Progress::More
    }

    fn is_idle(&self) -> bool {
        false
    }

    fn is_finished(&self) -> bool {
        false
    }
}

struct Elsewhere;

impl StreamStep for Elsewhere {
    fn id(&self) -> u64 {
        u64::MAX - 1
    }

    fn origin(&self) -> &'static str {
        "elsewhere"
    }

    fn step(&mut self, _cx: &mut Cx<'_>) -> Progress {
        Progress::Done
    }

    fn is_idle(&self) -> bool {
        false
    }

    fn is_finished(&self) -> bool {
        false
    }

    fn waits_elsewhere(&self) -> bool {
        true
    }
}

async fn run_ready() {
    for _ in 0..1_000 {
        tokio::task::yield_now().await;
    }
}

/// The harness can sleep while a non-idle stream waits on another thread.
#[test]
fn a_stream_waiting_for_another_thread_leaves_the_core_no_work() {
    let TestCore { core, rt, lane } = TestCore::new();
    let (_ui, input) = input_lane();
    let local = LocalSet::new();
    local.spawn_local(CoreLoop::new(core.clone(), input, lane, PublishedViews::default()).run());
    local.block_on(&rt, async {
        run_ready().await;
        core.update(|cx| cx.attach_stream(Elsewhere))
            .expect("the editor is free");
        run_ready().await;
        let a = core.activity();
        assert!(!a.streams_idle && a.streams_wait_elsewhere, "{a:?}");
        core.update(|cx| {
            cx.attach_stream(Endless {
                id: u64::MAX,
                steps: Rc::new(Cell::new(0)),
            })
        })
        .expect("the editor is free");
        let a = core.activity();
        assert!(!a.streams_wait_elsewhere, "the endless stream has work: {a:?}");
    });
}

#[test]
fn the_loop_backs_off_after_sixty_four_self_wakes_in_a_row() {
    let TestCore { core, rt, lane } = TestCore::new();
    let (_ui, input) = input_lane();
    let local = LocalSet::new();
    local.spawn_local(CoreLoop::new(core.clone(), input, lane, PublishedViews::default()).run());
    let steps = Rc::new(Cell::new(0));
    let counted = Rc::clone(&steps);
    local.block_on(&rt, async {
        run_ready().await;
        core.update(|cx| {
            cx.attach_stream(Endless {
                id: u64::MAX,
                steps: counted,
            })
        })
        .expect("the editor is free");
        run_ready().await;
        let stats = core.stats();
        assert_eq!(stats.self_wakes(), u64::from(MAX_SELF_WAKES));
        assert!(!stats.work_left(), "the loop waits for an external wake");
        let stepped = steps.get();
        run_ready().await;
        assert_eq!(
            steps.get(),
            stepped,
            "nothing runs until something wakes the loop"
        );
        core.update(|_| ()).expect("the editor is free");
        run_ready().await;
        assert_eq!(core.stats().self_wakes(), 2 * u64::from(MAX_SELF_WAKES));
        assert!(steps.get() > stepped);
    });
}

struct GatedSaves {
    events: Mutex<Vec<String>>,
    files: Mutex<std::collections::HashMap<PathBuf, Bytes>>,
    saves: AtomicUsize,
    entered: Notify,
    release: Semaphore,
    stamp: AtomicU64,
}

impl GatedSaves {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            files: Mutex::default(),
            saves: AtomicUsize::new(0),
            entered: Notify::new(),
            release: Semaphore::new(0),
            stamp: AtomicU64::new(0),
        }
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().expect("not poisoned").clone()
    }

    fn log(&self, event: String) {
        self.events.lock().expect("not poisoned").push(event);
    }
}

struct Gated(Arc<GatedSaves>);

impl Vfs for Gated {
    fn read(&self, _p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        Box::pin(async { Err(io::ErrorKind::NotFound.into()) })
    }

    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        let present = self.0.files.lock().expect("files").contains_key(p);
        Box::pin(async move { present.then(Stat::default).ok_or(io::ErrorKind::NotFound.into()) })
    }

    fn list_dir(&self, _p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn save(&self, path: &Path, data: Bytes, _request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        let path = path.to_owned();
        let fs = Arc::clone(&self.0);
        let first = fs.saves.fetch_add(1, Ordering::SeqCst) == 0;
        let text = String::from_utf8_lossy(&data).into_owned();
        Box::pin(async move {
            fs.log(format!("start {text}"));
            if first {
                fs.entered.notify_one();
                fs.release.acquire().await.expect("never closed").forget();
            }
            fs.files.lock().expect("files").insert(path, data);
            fs.log(format!("end {text}"));
            Ok(SavedFile {
                stat: Stat::default(),
                hash: u128::from(fs.stamp.fetch_add(1, Ordering::SeqCst)),
                how: How::Replace,
                referent: None,
            })
        })
    }
}

#[test]
fn a_picker_file_that_disappears_between_stat_and_read_is_not_a_new_file() {
    let path = Path::new("/virtual/main.cpp:2");
    let fs = Arc::new(GatedSaves::new());
    // Only stat sees this entry. Gated::read always returns NotFound.
    fs.files
        .lock()
        .expect("files")
        .insert(path.to_owned(), Bytes::new());
    let t = TestCore::with_vfs(move |_| Arc::new(Gated(fs)));
    let view = t.window();
    let before = t.scratch();
    let result = LocalSet::new().block_on(
        &t.rt,
        ned_core::files::visit::find_at(&t.core, view, path, None, &CancelToken::detached()),
    );
    assert!(result.is_err(), "{result:?}");
    t.core
        .read(|r| {
            let ed = r.editor();
            assert!(ed.buffers.visiting(path).is_none());
            assert_eq!(ed.views[view].buffer, before);
        })
        .expect("free");
}

#[test]
fn closing_after_save_keeps_edits_made_during_the_write() {
    let fs = Arc::new(GatedSaves::new());
    let vfs = Arc::clone(&fs);
    let t = TestCore::with_vfs(move |_| Arc::new(Gated(vfs)));
    let b = t.scratch();
    t.core
        .update(|cx| {
            cx.editor().buffers.get_mut(b).expect("buffer").file = Some(FileBinding {
                path: PathBuf::from("/virtual/notes.txt"),
                ..FileBinding::default()
            });
            cx.edit(b).expect("writable").insert(0, "x").expect("empty");
        })
        .expect("free");
    let token = CancelToken::detached();
    let may_close = LocalSet::new().block_on(&t.rt, async {
        let closing = ned_core::files::save::save_for_close(&t.core, b, &token);
        let typing = async {
            fs.entered.notified().await;
            t.core
                .update(|cx| cx.edit(b).expect("writable").insert(1, "y").expect("at end"))
                .expect("free");
            fs.release.add_permits(1);
        };
        tokio::join!(closing, typing).0.expect("saved")
    });
    assert_eq!(fs.events(), ["start x", "end x"]);
    assert!(!may_close, "the saved snapshot lacks the second edit");
    t.core
        .read(|r| {
            let buffer = r.editor().buffers.get(b).expect("still open");
            assert!(buffer.modified());
        })
        .expect("free");
    assert_eq!(t.text(b), "xy");
}

#[test]
fn queued_save_as_rechecks_which_file_is_visited() {
    use ned_core::files::save::{save_as, write_path};
    use ned_core::prompt::Asker;
    let fs = Arc::new(GatedSaves::new());
    let vfs = Arc::clone(&fs);
    let t = TestCore::with_vfs(move |_| Arc::new(Gated(vfs)));
    let b = t.scratch();
    let a = PathBuf::from("/virtual/a.txt");
    let other = PathBuf::from("/virtual/b.txt");
    let token = CancelToken::detached();
    let asker = t
        .core
        .update(|cx| {
            cx.editor().buffers.get_mut(b).expect("buffer").file = Some(FileBinding {
                path: a.clone(),
                ..FileBinding::default()
            });
            cx.edit(b).expect("writable").insert(0, "x").expect("empty");
            Asker::focused(cx.editor(), token.clone()).expect("window")
        })
        .expect("free");
    LocalSet::new().block_on(&t.rt, async {
        let to = write_path(&t.core, b, asker.clone(), other.clone()).expect("B");
        let first = save_as(&t.core, b, to, &token);
        let second = async {
            fs.entered.notified().await;
            t.core
                .update(|cx| cx.edit(b).expect("writable").insert(1, "y").expect("at end"))
                .expect("free");
            let back = write_path(&t.core, b, asker, a.clone()).expect("A");
            let saving = save_as(&t.core, b, back, &token);
            tokio::join!(biased; saving, async { fs.release.add_permits(1) }).0
        };
        let (first, second) = tokio::join!(first, second);
        first.expect("saved B");
        second.expect("saved A");
    });
    let files = fs.files.lock().expect("files");
    assert_eq!(&files[&other][..], b"x");
    assert_eq!(&files[&a][..], b"xy");
    t.core
        .read(|r| {
            let buf = r.editor().buffers.get(b).expect("buffer");
            assert_eq!(buf.file.as_ref().expect("binding").path, a);
            assert!(!buf.modified());
        })
        .expect("free");
}

#[test]
fn a_review_save_waiting_for_save_as_cannot_follow_the_buffer_to_another_file() {
    use ned_core::files::save::{SaveGuard, save_as, save_for_client, save_guarded, write_path};
    use ned_core::prompt::Asker;
    let fs = Arc::new(GatedSaves::new());
    let vfs = Arc::clone(&fs);
    let t = TestCore::with_vfs(move |_| Arc::new(Gated(vfs)));
    let b = t.scratch();
    let a = PathBuf::from("/virtual/a.txt");
    let other = PathBuf::from("/virtual/b.txt");
    let token = CancelToken::detached();
    let asker = t
        .core
        .update(|cx| {
            cx.editor().buffers.get_mut(b).expect("buffer").file = Some(FileBinding {
                path: a.clone(),
                ..FileBinding::default()
            });
            Asker::focused(cx.editor(), token.clone()).expect("window")
        })
        .expect("free");
    LocalSet::new().block_on(&t.rt, async {
        let to = write_path(&t.core, b, asker, other.clone()).expect("B");
        let first = save_as(&t.core, b, to, &token);
        let review = async {
            fs.entered.notified().await;
            t.core
                .update(|cx| cx.edit(b).expect("writable").insert(0, "review").expect("empty"))
                .expect("free");
            let mut guard = SaveGuard {
                path: &a,
                version: t
                    .core
                    .read(|r| r.editor().buffers.get(b).expect("buffer").version())
                    .expect("free"),
                form: None,
                existed: Some(true),
            };
            let saving = save_guarded(&t.core, b, &token, &mut guard);
            let client = save_for_client(&t.core, b, &token);
            let (review, answer, ()) =
                tokio::join!(biased; saving, client, async { fs.release.add_permits(1) });
            assert!(matches!(answer, Err(ned_core::CmdError::Cancelled)));
            review
        };
        let (first, second) = tokio::join!(first, review);
        first.expect("saved B");
        assert_eq!(second.expect("guard checked"), None);
    });
    let files = fs.files.lock().expect("files");
    assert_eq!(&files[&other][..], b"");
    assert!(!files.contains_key(&a));
    assert_eq!(t.text(b), "review");
    assert!(
        t.core
            .read(|r| r.editor().buffers.get(b).expect("buffer").modified())
            .expect("free")
    );
}

/// As in `LocalVfs::save`, dropping the future leaves the I/O job running.
struct PoolDisk {
    cpu: CpuPool,
    disk: Arc<Mutex<Option<String>>>,
    log: Arc<Mutex<Vec<String>>>,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
    first_started: Arc<Notify>,
}

impl Vfs for PoolDisk {
    fn read(&self, _p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        Box::pin(async { Err(io::ErrorKind::NotFound.into()) })
    }

    fn stat(&self, _p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        let present = self.disk.lock().expect("disk").is_some();
        Box::pin(async move { present.then(Stat::default).ok_or(io::ErrorKind::NotFound.into()) })
    }

    fn list_dir(&self, _p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the slow write blocks its I/O worker, never the core, until the test releases it"
    )]
    fn save(&self, _p: &Path, data: Bytes, _request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        let text = String::from_utf8_lossy(&data).into_owned();
        let (disk, log, started) = (
            Arc::clone(&self.disk),
            Arc::clone(&self.log),
            Arc::clone(&self.first_started),
        );
        let gate = self.gate.lock().expect("not poisoned").take();
        let job = self.cpu.run(Prio::Io, CancelToken::never(), move |_| {
            log.lock().expect("not poisoned").push(format!("start {text}"));
            if let Some(gate) = gate {
                started.notify_one();
                gate.recv().expect("the test releases the write");
            }
            *disk.lock().expect("not poisoned") = Some(text.clone());
            log.lock().expect("not poisoned").push(format!("renamed {text}"));
            Ok(SavedFile {
                stat: Stat::default(),
                hash: 0,
                how: How::Replace,
                referent: None,
            })
        });
        Box::pin(async move {
            job.await
                .unwrap_or_else(|_| Err(io::ErrorKind::Interrupted.into()))
        })
    }
}

#[test]
fn a_quit_during_a_write_keeps_the_saves_in_order() {
    let disk = Arc::new(Mutex::new(None));
    let log = Arc::new(Mutex::new(Vec::new()));
    let (release, gate) = mpsc::channel();
    let first_started = Arc::new(Notify::new());
    let (d, l, s) = (Arc::clone(&disk), Arc::clone(&log), Arc::clone(&first_started));
    // Several I/O workers, as in production, so a second write could run beside the first.
    let t = TestCore::with_vfs(move |_cpu| {
        Arc::new(PoolDisk {
            cpu: CpuPool::new(PoolConfig {
                cpu_permits: 2,
                io_workers: 4,
            }),
            disk: d,
            log: l,
            gate: Mutex::new(Some(gate)),
            first_started: s,
        })
    });
    let b = t.scratch();
    t.core
        .update(|cx| {
            if let Some(buf) = cx.editor().buffers.get_mut(b) {
                buf.file = Some(FileBinding {
                    path: PathBuf::from("/virtual/notes.txt"),
                    ..FileBinding::default()
                });
            }
            cx.edit(b).expect("writable").insert(0, "one").expect("empty");
        })
        .expect("free");
    let quit = CancelToken::detached();
    let local = LocalSet::new();
    let (first, second) = local.block_on(&t.rt, async {
        let first = save(&t.core, b, &quit);
        let rest = async {
            first_started.notified().await;
            quit.cancel();
            tokio::time::sleep(Duration::from_millis(10)).await;
            t.core
                .update(|cx| cx.edit(b).expect("writable").insert(3, " two").expect("inside"))
                .expect("free");
            let second_token = CancelToken::detached();
            let saving = save(&t.core, b, &second_token);
            let finish_first = async {
                // Long enough for the second save to start writing, if it did not wait for the first.
                tokio::time::sleep(Duration::from_millis(100)).await;
                release.send(()).expect("the first write waits");
            };
            tokio::join!(saving, finish_first).0
        };
        tokio::join!(first, rest)
    });
    assert_eq!(
        first.ok(),
        Some(Saved::Written),
        "a started write runs to its end"
    );
    assert_eq!(second.ok(), Some(Saved::Written));
    assert_eq!(
        *log.lock().expect("not poisoned"),
        ["start one", "renamed one", "start one two", "renamed one two"]
    );
    assert_eq!(disk.lock().expect("not poisoned").as_deref(), Some("one two"));
    let modified = t
        .core
        .read(|r| r.editor().buffers.get(b).map(|buf| buf.modified()))
        .expect("free");
    assert_eq!(modified, Some(false), "the newer save is the saved state");
}

#[test]
fn a_panic_inside_update_leaves_no_half_done_edit() {
    let t = TestCore::new();
    let b = t.scratch();
    t.core
        .update(|cx| cx.edit(b).expect("writable").insert(0, "kept ").expect("empty"))
        .expect("free");
    // Model a Lua caller continuing after a failed `pcall` around a `ned.*` function.
    let caught = panic::catch_unwind(AssertUnwindSafe(|| {
        t.core.update(|cx| {
            cx.edit(b)
                .expect("writable")
                .insert(0, "half-done ")
                .expect("inside");
            panic!("a bug inside update, after the first edit");
        })
    }));
    let payload = caught.expect_err("the panic goes on to whoever catches it");
    assert_eq!(
        panic_message(&*payload),
        "a bug inside update, after the first edit",
        "with its own payload"
    );
    // The next update would commit any edit left open by the panic.
    t.core
        .update(|cx| cx.edit(b).expect("writable").insert(0, "x").expect("empty"))
        .expect("free");
    assert_eq!(t.text(b), "xkept ");
    let (tainted, reported) = t
        .core
        .read(|r| {
            let ed = r.editor();
            let reported = ed
                .messages
                .lines()
                .filter(|line| line.contains("a bug inside update"))
                .count();
            (ed.is_tainted(), reported)
        })
        .expect("free");
    assert!(tainted, "a contained panic taints the editor");
    assert_eq!(reported, 1, "and is reported once");
}
