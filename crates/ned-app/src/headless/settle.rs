// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Quiet requires several yields without progress or runnable work. Input behind a closed
//! gate can wait. Only [`settled`] advances the manual clock. Tokio time is independent.

use std::time::Duration;

use ned_base::{Clock, CpuPool, ManualClock};
use ned_core::AsyncCx;
use ned_core::buffer::BufferFlags;
use ned_core::files::marks::{FileMark, marks};
use ned_core::prompt::buffer;
// The timeout tests can drive this deadline while the editor's manual clock stays put.
use tokio::time::Instant;

use super::fakes::FakeUi;

/// How far one settle advances the manual clock at most: repeating timers never settle by themselves.
pub const MAX_ADVANCE: Duration = Duration::from_secs(60);

const STABLE_YIELDS: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the editor did not settle within {limit:?}; pending: {pending}; live tasks: {tasks}")]
pub struct Timeout {
    pub limit: Duration,
    pub pending: String,
    pub tasks: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Progress {
    turns: u64,
    polls: u64,
    inputs: u64,
    taken: u64,
}

pub async fn quiet(
    core: &AsyncCx,
    ui: &mut FakeUi,
    cpu: &CpuPool,
    real_time: bool,
    limit: Duration,
) -> Result<(), Timeout> {
    quiet_until(core, ui, cpu, real_time, limit, |_| false).await
}

/// Stops at a requested frame even if a stream of redraws keeps the core busy.
pub(super) async fn quiet_until(
    core: &AsyncCx,
    ui: &mut FakeUi,
    cpu: &CpuPool,
    real_time: bool,
    limit: Duration,
    painted: impl Fn(&FakeUi) -> bool,
) -> Result<(), Timeout> {
    let started = Instant::now();
    let mut stable = 0;
    let mut taken = 0;
    loop {
        let previous = taken;
        taken += u64::from(ui.take_pending(&*core.services().clock));
        let before = progress(core, taken);
        tokio::task::yield_now().await;
        taken += u64::from(ui.take_pending(&*core.services().clock));
        if taken != previous && painted(ui) {
            return Ok(());
        }
        let after = progress(core, taken);
        let a = core.activity();
        let input_ready = a.inputs < ui.sent() && a.gate_open;
        // A stream waiting on a worker can sleep like a CPU job. Other streams need core turns.
        let streams_waiting = !a.streams_idle && a.streams_wait_elsewhere;
        // The manual clock can reach the redisplay deadline only after the core goes quiet.
        let waiting = !cpu.is_idle() || !services_idle(core) || (real_time && a.quiet) || streams_waiting;
        let busy =
            input_ready || waiting || a.scripts_queued || !a.streams_idle || a.work_left || a.events_queued;
        if before == after && !busy {
            stable += 1;
            if stable >= STABLE_YIELDS {
                return Ok(());
            }
        } else {
            stable = 0;
        }
        if before == after && waiting {
            // Spinning ties benchmark instruction counts to wall time.
            tokio::time::sleep(Duration::from_millis(1).min(limit.saturating_sub(started.elapsed()))).await;
        }
        if started.elapsed() >= limit {
            return Err(timeout(
                core,
                limit,
                pending_work(core, cpu, input_ready, real_time),
            ));
        }
    }
}

/// Inspects buffers and services only for the timeout report. A live task may just be a listener.
fn pending_work(core: &AsyncCx, cpu: &CpuPool, input: bool, real_time: bool) -> String {
    let mut pending = Vec::new();
    let _ = core.read(|r| {
        let ed = r.editor();
        for (_, b) in ed.buffers.iter() {
            if b.file.is_some() && marks(ed, b).contains(&FileMark::Busy) {
                let action = if b.flags.contains(BufferFlags::LOADING) {
                    "load"
                } else {
                    "save"
                };
                pending.push(format!("{action} {}", b.name()));
            }
        }
    });
    let jobs = cpu.in_flight();
    if jobs != 0 {
        pending.push(format!("pool jobs: {jobs}"));
    }
    let services = core.services();
    let a = core.activity();
    for (busy, name) in [
        (!services.jobs.is_idle(), "job service"),
        (!services.watch.is_idle(), "file watch"),
        (!services.store.is_idle(), "store writer"),
        (!a.streams_idle, "stream"),
        (input, "input"),
        (a.scripts_queued, "scripts"),
        (a.work_left, "core work"),
        (a.events_queued, "events"),
        (real_time && a.quiet, "redisplay"),
    ] {
        if busy {
            pending.push(name.to_owned());
        }
    }
    if pending.is_empty() {
        return "waiting for stable yields".into();
    }
    pending.join(", ")
}

/// Skip recurring polls, which would become due again after every advance.
pub async fn settled(
    core: &AsyncCx,
    ui: &mut FakeUi,
    cpu: &CpuPool,
    clock: Option<&ManualClock>,
    limit: Duration,
) -> Result<(), Timeout> {
    let start = clock.map(ManualClock::now);
    loop {
        quiet(core, ui, cpu, clock.is_none(), limit).await?;
        let (Some(clock), Some(start)) = (clock, start) else {
            return Ok(());
        };
        // Trust questions check the quiet interval on input without waking the idle editor.
        let trust = core
            .read(|r| {
                let ed = r.editor();
                buffer::trust_ready_at(ed, buffer::innermost(ed, ed.focused_frame()?)?)
            })
            .ok()
            .flatten()
            .filter(|at| *at > clock.now());
        match clock.next_deadline().into_iter().chain(trust).min() {
            Some(next) if next.duration_since(start) <= MAX_ADVANCE => clock.advance_to(next),
            _ => return Ok(()),
        }
    }
}

/// Tests wait for running jobs separately. Armed watch and store deadlines count as idle
/// so the manual clock can advance to them.
fn services_idle(core: &AsyncCx) -> bool {
    let services = core.services();
    services.watch.is_idle() && services.store.is_idle() && services.jobs.is_idle()
}

fn progress(core: &AsyncCx, taken: u64) -> Progress {
    let a = core.activity();
    Progress {
        turns: a.turns,
        polls: a.polls,
        inputs: a.inputs,
        taken,
    }
}

pub(super) fn timeout(core: &AsyncCx, limit: Duration, pending: String) -> Timeout {
    let tasks = core
        .live_tasks()
        .into_iter()
        .map(|(name, scope)| format!("{name} ({scope:?})"))
        .collect::<Vec<_>>()
        .join(", ");
    Timeout {
        limit,
        pending,
        tasks,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use std::{fs, io};

    use futures_util::FutureExt;
    use futures_util::future::BoxFuture;
    use ned_platform::fs::{Bytes, DirEntry, Expect, SaveRequest, SavedFile, Stat, Vfs};
    use tokio::sync::Notify;

    use crate::assemble::ServiceOverrides;
    use crate::headless::harness::{Harness, HarnessOpts};
    use crate::runtime::{StartupFile, visit_startup_files};

    #[derive(Clone)]
    enum Delay {
        Write(Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>),
        Stat(&'static str, Arc<Notify>),
        Read(&'static str, Arc<Notify>),
    }

    struct SlowDisk {
        inner: Arc<dyn Vfs>,
        delay: Delay,
    }

    impl Vfs for SlowDisk {
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            if let Delay::Read(name, release) = &self.delay
                && path.ends_with(name)
            {
                let path = path.to_owned();
                return Box::pin(async move {
                    release.notified().await;
                    self.inner.read(&path).await
                });
            }
            self.inner.read(path)
        }

        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            let stat = self.inner.stat(path);
            if let Delay::Stat(name, release) = &self.delay
                && path.ends_with(name)
            {
                return Box::pin(async move {
                    release.notified().await;
                    stat.await
                });
            }
            stat
        }

        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.inner.list_dir(path)
        }

        fn create_dir_all(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.inner.create_dir_all(path)
        }

        fn save(
            &self,
            path: &Path,
            data: Bytes,
            request: &SaveRequest,
        ) -> BoxFuture<'_, io::Result<SavedFile>> {
            let path = path.to_owned();
            let request = request.clone();
            Box::pin(async move {
                if let Delay::Write(before_write) = &self.delay {
                    before_write().await;
                }
                self.inner.save(&path, data, &request).await
            })
        }

        fn remove_entry(
            &self,
            path: &Path,
            entry: &ned_platform::fs::EntryId,
            _: ned_base::CancelToken,
        ) -> BoxFuture<'_, io::Result<()>> {
            // An in-flight remote deletion can finish even after cancellation.
            let (path, entry) = (path.to_owned(), entry.clone());
            Box::pin(async move {
                if let Delay::Write(before_write) = &self.delay {
                    before_write().await;
                }
                self.inner
                    .remove_entry(&path, &entry, ned_base::CancelToken::never())
                    .await
            })
        }
    }

    fn slow_disk(delay: Delay) -> ServiceOverrides {
        ServiceOverrides {
            vfs: Some(Arc::new(move |inner| {
                Arc::new(SlowDisk {
                    inner,
                    delay: delay.clone(),
                })
            })),
            ..ServiceOverrides::default()
        }
    }

    fn delayed_visit() -> (Harness, Arc<Notify>) {
        let release = Arc::new(Notify::new());
        let h = Harness::new(HarnessOpts {
            files: vec![("notes.txt".into(), "notes\n".into())],
            services: slow_disk(Delay::Stat("notes.txt:1", Arc::clone(&release))),
            ..HarnessOpts::default()
        })
        .expect("a harness");
        (h, release)
    }

    fn emacs_with(h: &mut Harness, init: &'static str) {
        use ned_lua::unit::{self, UnitOptions};

        let setup = h.run("emacs", move |core| async move {
            for scheme in unit::run_scheme(&core, true) {
                assert!(scheme.ok(), "{:?}", scheme.lines());
            }
            let init = unit::run_source(&core, "init.lua", init.as_bytes(), &UnitOptions::startup());
            assert!(init.ok(), "{:?}", init.lines());
        });
        assert!(setup.is_some());
    }

    #[test]
    fn startup_restores_a_saved_place_only_without_an_explicit_position() {
        let mut h = Harness::new(HarnessOpts::default()).unwrap();
        emacs_with(&mut h, "ned.opt.files.restore_cursor = true");
        for (name, suffix, at, expected) in [
            ("plain.txt", "", None, "one\nxtwo\n"),
            ("plus.txt", "", Some((0, 0)), "xone\ntwo\n"),
            ("named.txt", ":1:1", None, "xone\ntwo\n"),
        ] {
            h.fixture().write(name, "one\ntwo\n").unwrap();
            let path = h.path(name);
            let file = StartupFile {
                path: h.path(&format!("{name}{suffix}")),
                at,
            };
            h.run("startup", move |core| async move {
                core.services()
                    .store
                    .keep_places(&[(path, (1, 0))], std::time::SystemTime::now());
                visit_startup_files(&core, &[file]).await;
            })
            .unwrap();
            h.type_text("x").settle();
            assert_eq!(h.buffer(name), expected);
        }
    }

    #[test]
    fn startup_typing_waits_for_the_requested_file_and_position_after_restore() {
        use ned_core::session::{doc, record, restore};

        for previous in ["old.txt", "notes.txt"] {
            let (mut h, release) = delayed_visit();
            emacs_with(&mut h, "ned.opt.session.restore = 'always'");
            h.fixture().write("old.txt", "old\n").unwrap();
            h.fixture().write("notes.txt", "one\ntwo\n").unwrap();
            h.keys("C-x C-f").type_text(previous).keys("RET").settle();
            let file = StartupFile {
                path: h.path("notes.txt:1"),
                at: Some((1, 1)),
            };
            let opened = h.run("startup", move |core| async move {
                let capture = core.read(|r| record::capture(r.editor())).unwrap();
                let session = record::finish(&core, capture);
                core.services()
                    .store
                    .document::<doc::SessionDoc>(doc::DOC)
                    .update(|stored| *stored = session);
                core.update(|cx| {
                    let ed = cx.editor();
                    let buffer = ed.buffers.by_name(previous).unwrap();
                    ed.kill_buffer(buffer);
                    restore::starts_in_focused_frame(ed);
                })
                .unwrap();
                visit_startup_files(&core, &[file]).await;
                // The recorder gets a second start at startup.idle.
                record::start(&core).await;
            });
            assert!(opened.is_none(), "the location lookup is waiting");
            h.advance(Duration::from_millis(250)).type_text("x");
            assert!(!h.core().activity().gate_open);
            release.notify_one();
            h.settle();
            assert!(h.core().activity().gate_open);
            h.update(|cx| {
                let ed = cx.editor();
                assert!(ed.ext.get::<restore::StartupRestore>().unwrap().0.is_empty());
                let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
                assert_eq!(ed.views[view].buffer, ed.buffers.by_name("notes.txt").unwrap());
            });
            assert_eq!(h.buffer("notes.txt"), "one\ntxwo\n");
        }
    }

    #[test]
    fn startup_keeps_typing_for_the_first_visit_while_ssh_asks_and_another_client_opens_a_file() {
        use crate::headless::ext::api;
        use ned_api::methods::from_json;
        use ned_core::Value;
        use serde_json::json;

        for init in [
            "ned.opt.session.restore = 'always'",
            "ned.opt.session.restore = 'after_crash'",
        ] {
            let release = Arc::new(Notify::new());
            let mut h = Harness::new(HarnessOpts {
                files: vec![
                    ("notes.txt".into(), "one\ntwo\n".into()),
                    ("other.txt".into(), "other".into()),
                ],
                services: slow_disk(Delay::Stat("notes.txt:2:2", Arc::clone(&release))).or(api::services()),
                ..Default::default()
            })
            .unwrap();
            emacs_with(&mut h, init);
            h.update(ned_api::server::before_visits)
                .unwrap()
                .expect("listener");
            api::call(&mut h, "start", vec![]).unwrap();
            let other = api::call(&mut h, "client", vec![]).unwrap();
            let ssh = api::call(&mut h, "client", vec![]).unwrap();
            let file = StartupFile::from(h.path("notes.txt:2:2"));
            assert!(
                h.run("startup", move |core| async move {
                    visit_startup_files(&core, &[file]).await;
                })
                .is_none()
            );
            h.advance(Duration::from_millis(250)).type_text("x");
            let open = from_json(&json!({"path": h.path("other.txt")}));
            let pending = api::call(&mut h, "send", vec![other, Value::from("file.open"), open]).unwrap();
            let prompt = from_json(&json!({"prompt": "Password for host: "}));
            let answer = api::call(&mut h, "send", vec![ssh, Value::from("askpass.read"), prompt]).unwrap();
            h.wait_for(|h| h.screen().contains("Password for"), Duration::from_secs(5))
                .unwrap();
            h.keys("p w RET").settle();
            let reply = api::call(&mut h, "wait", vec![answer]).unwrap();
            assert_eq!(reply, from_json(&json!({"result":{"answer":"pw"}})));
            assert!(!h.core().activity().gate_open);
            assert_eq!(
                api::call(&mut h, "poll", vec![pending.clone()]).unwrap(),
                Value::Nil
            );
            release.notify_one();
            h.settle();
            assert_eq!(h.buffer("notes.txt"), "one\ntxwo\n");
            api::call(&mut h, "startup_idle", vec![]).unwrap();
            let Value::Map(reply) = api::call(&mut h, "wait", vec![pending]).unwrap() else {
                panic!("missing file.open reply");
            };
            assert!(reply.contains_key("result"), "{reply:?}");
            assert_eq!(h.buffer("other.txt"), "other");
        }
    }

    #[test]
    fn a_delayed_location_visit_keeps_its_advertised_interrupt_after_the_gate_opens() {
        for key in ["C-g", "<f7>"] {
            let (mut h, release) = delayed_visit();
            let init = if key == "<f7>" {
                r#"ned.opt.keys.interrupt_keys = { "<f7>" }"#
            } else {
                ""
            };
            emacs_with(&mut h, init);
            h.fixture()
                .write("original.txt", "original\n")
                .expect("the starting file");
            h.keys("C-x C-f").type_text("original.txt").keys("RET").settle();
            assert_eq!(h.buffer("original.txt"), "original\n");
            h.record_screens()
                .keys("C-x C-f")
                .type_text("notes.txt:1")
                .keys("RET");
            h.advance(Duration::from_millis(250));
            assert!(h.core().activity().gate_open);
            let log = h.buffer("Messages");
            assert!(
                log.lines().any(|line| line == "⋯ file.find"),
                "backgrounding is still logged: {log}"
            );
            let notice = h.echo().unwrap_or_default();
            assert!(
                notice.contains("Opening") && notice.contains(&format!("{key} to cancel")),
                "{notice}"
            );
            h.keys(key);
            let screens = h.screens();
            assert!(screens.iter().any(|s| s.contains("Opening ")), "{screens:?}");
            assert!(!h.screen().contains("Opening "), "{screens:?}");
            release.notify_one();
            h.settle().keys("x");
            assert_eq!(
                h.buffer("original.txt"),
                "xoriginal\n",
                "the late result did not replace the original buffer"
            );
        }
    }

    #[test]
    fn a_slow_other_window_visit_stays_in_the_tab_that_requested_it() {
        use ned_core::{server, view::tab};

        for close in [false, true] {
            let (mut h, release) = delayed_visit();
            emacs_with(&mut h, "");
            h.keys("C-x 4 f").type_text("notes.txt:1").keys("RET");
            h.advance(Duration::from_millis(250));
            assert!(h.core().activity().gate_open);
            let (first, origin, second, selected, buffer) = h.update(|cx| {
                let ed = cx.editor();
                let first = ed.focused_frame().expect("first frame");
                let origin = ed.focused_view(first).expect("original window");
                let buffer = ed.views[origin].buffer;
                if !close {
                    tab::new_tab(ed, first, None, buffer).expect("another tab");
                }
                let second = ed.create_frame(buffer, (640, 480), 1.0);
                assert!(server::focus_frame(ed, second));
                let selected = ed.focused_view(second).expect("second window");
                if close {
                    server::close_frame(cx, first).expect("closed");
                }
                (first, origin, second, selected, buffer)
            });
            release.notify_one();
            h.settle();
            h.update(|cx| {
                let ed = cx.editor();
                assert_eq!(ed.focused_frame(), Some(second));
                assert_eq!(ed.frames[second].tabs[0].windows(), [selected]);
                assert_eq!(ed.views[selected].buffer, buffer);
                if !close {
                    let frame = &ed.frames[first];
                    assert_eq!(frame.current, 1);
                    assert_eq!(frame.tabs[1].windows().len(), 1);
                    let tab = &frame.tabs[0];
                    assert_eq!(tab.selected, origin);
                    let notes = ed.buffers.by_name("notes.txt").expect("loaded");
                    assert!(
                        tab.windows()
                            .iter()
                            .any(|&v| v != origin && ed.views[v].buffer == notes)
                    );
                }
            });
        }
    }

    // Only the first write waits. An unqueued second write would finish before it.
    fn pause_first_write() -> (ServiceOverrides, Arc<AtomicUsize>, Arc<Notify>) {
        let writes = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());
        let count = Arc::clone(&writes);
        let first = Arc::clone(&release);
        let services = slow_disk(Delay::Write(Arc::new(move || {
            let wait = count.fetch_add(1, Ordering::SeqCst) == 0;
            let first = Arc::clone(&first);
            async move {
                if wait {
                    first.notified().await;
                }
            }
            .boxed()
        })));
        (services, writes, release)
    }

    #[test]
    fn macros_named_or_rebound_during_a_write_reach_the_next_save() {
        let (services, writes, release) = pause_first_write();
        let mut h = Harness::new(HarnessOpts {
            services,
            ..HarnessOpts::default()
        })
        .expect("a harness");
        let path = h.isolation().dirs().config().join("macros.lua");
        h.keys("<f3> a <f4> C-x C-k n first RET M-x macro.save RET")
            .settle();
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        h.keys("C-x C-k b <f5> <f3> b <f4> C-x C-k n later RET").settle();
        release.notify_one();
        h.settle();
        let saved = fs::read_to_string(&path).expect("the initial snapshot");
        assert!(saved.contains(r#"define("first", "a")"#));
        assert!(!saved.contains("later"));
        h.keys("M-x macro.save RET").settle();
        let saved = fs::read_to_string(path).expect("the next save");
        assert!(
            saved.contains(r#"define("first", "a", { key = "<f5>" })"#),
            "{saved}"
        );
        assert!(saved.contains(r#"define("later", "b")"#), "{saved}");
    }

    #[test]
    fn saving_a_macro_keeps_a_file_created_during_the_write() {
        let (services, writes, release) = pause_first_write();
        let mut h = Harness::new(HarnessOpts {
            services,
            ..HarnessOpts::default()
        })
        .expect("a harness");
        let path = h.isolation().dirs().config().join("macros.lua");
        h.keys("<f3> a <f4> C-x C-k n first RET M-x macro.save RET")
            .settle();
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        fs::write(&path, "ned.macro.define(\"other\", \"b\")\n").unwrap();
        release.notify_one();
        h.settle();
        let saved = fs::read_to_string(path).unwrap();
        assert!(saved.contains(r#"define("other", "b")"#), "{saved}");
        assert!(saved.contains(r#"define("first", "a")"#), "{saved}");
        assert_eq!(writes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn deleting_a_macro_preserves_a_new_definition_with_the_same_size_and_time() {
        let (services, writes, release) = pause_first_write();
        let mut h = Harness::new(HarnessOpts {
            services,
            ..HarnessOpts::default()
        })
        .expect("a harness");
        let path = h.isolation().dirs().config().join("macros.lua");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "ned.macro.define(\"first\", \"a\")\n").unwrap();
        let stamp = fs::metadata(&path).unwrap().modified().unwrap();
        h.keys("M-x settings.reload RET").settle();
        h.keys("C-x C-k k").settle();
        h.keys("first RET").settle();
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        let changed = "ned.macro.define(\"first\", \"b\")\n";
        fs::write(&path, changed).unwrap();
        ned_platform::test_tools::set_modified(&path, stamp).unwrap();
        release.notify_one();
        h.settle();
        assert_eq!(fs::read_to_string(path).unwrap(), changed);
        assert_eq!(h.echo().as_deref(), Some("Keyboard macro first changed on disk"));
        assert!(h.update(|cx| cx.editor().reg.commands.id("macro.first").is_some()));
    }

    #[test]
    fn reopening_a_short_hex_read_retries_the_file() {
        let release = Arc::new(Notify::new());
        let mut h = Harness::new(HarnessOpts {
            files: vec![("bytes.bin".into(), "abcd".into())],
            services: slow_disk(Delay::Read("bytes.bin", Arc::clone(&release))),
            ..HarnessOpts::default()
        })
        .expect("a harness");
        h.keys("M-x hex.find_file RET bytes.bin RET");
        h.fixture()
            .write("bytes.bin", "ab")
            .expect("shortened after stat");
        release.notify_one();
        h.settle();
        assert!(
            h.buffer("Messages")
                .contains("the hex view shows the first 2 bytes only")
        );
        h.fixture().write("bytes.bin", "abcd").expect("restored");
        release.notify_one();
        h.keys("M-x hex.find_file RET bytes.bin RET").settle();
        assert!(h.buffer("bytes.bin (hex)").starts_with("00000000: 6162 6364"));
    }

    #[test]
    fn overlapping_hex_saves_publish_the_newest_bytes_last() {
        let (services, writes, release) = pause_first_write();
        let mut h = Harness::new(HarnessOpts {
            files: vec![("bytes.bin".into(), "0".into())],
            services,
            ..HarnessOpts::default()
        })
        .expect("a harness");
        h.keys("M-x hex.find_file RET bytes.bin RET").settle();
        h.keys("4 C-x C-s").settle();
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        h.keys("1 C-x C-s").settle();
        assert!(h.buffer("bytes.bin (hex)").starts_with("00000000: 41"));
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert!(h.buffer("Messages").contains("Waiting to save hex bytes"));
        assert_eq!(h.fixture().read("bytes.bin").as_deref(), Some("0"));
        release.notify_one();
        h.settle();
        assert_eq!(writes.load(Ordering::SeqCst), 2);
        assert_eq!(h.fixture().read("bytes.bin").as_deref(), Some("A"));
        assert!(!h.update(|cx| {
            let buffers = &cx.editor().buffers;
            let id = buffers.by_name("bytes.bin (hex)").expect("the hex buffer");
            buffers.get(id).expect("the view").modified()
        }));
    }

    fn leaving_during_a_save(command: &str) -> (Harness, Arc<Notify>) {
        let (services, writes, release) = pause_first_write();
        let mut h = Harness::new(HarnessOpts {
            files: vec![
                ("notes.txt".into(), "notes\n".into()),
                ("other.txt".into(), "other\n".into()),
            ],
            services,
            ..HarnessOpts::default()
        })
        .expect("a harness");
        h.update(crate::server::at_start);
        h.keys("C-x C-f notes.txt RET").type_text("new ").keys("C-x C-s");
        // Settling would run the spinner for a virtual minute.
        h.advance(Duration::from_millis(250));
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert!(
            h.echo().unwrap_or_default().starts_with("Saving "),
            "{}",
            h.screen()
        );
        h.keys(&format!("M-x {command} RET"));
        h.advance(Duration::from_millis(250));
        assert!(!leaves(&mut h), "{command} waits\n{}", h.buffer("Messages"));
        assert_eq!(question(&mut h), "", "the save can still answer it");
        (h, release)
    }

    fn agree(h: &mut Harness, command: &str) {
        if command == "editor.exit" {
            assert!(question(h).starts_with("Really exit "), "{}", question(h));
            h.keys("y").settle();
        }
    }

    fn leaves(h: &mut Harness) -> bool {
        h.update(|cx| {
            let ending = cx.editor().ext.get::<crate::server::Ending>();
            ending.is_some_and(|ending| ending.asked || ending.restart.is_some())
        })
    }

    /// Read the prompt buffer because the echo message omits the question.
    fn question(h: &mut Harness) -> String {
        h.update(|cx| {
            let ed = cx.editor();
            let (_, prompt) = ed.prompts.iter().last()?;
            let text = ed.buffers.get(prompt.buffer)?.text();
            Some(text.slice(0..text.len()).to_string())
        })
        .unwrap_or_default()
    }

    #[test]
    fn a_called_exit_copies_an_undo_while_the_save_is_writing() {
        let (services, writes, release) = pause_first_write();
        let mut h = Harness::new(HarnessOpts {
            files: vec![("notes.txt".into(), "notes\n".into())],
            services,
            ..HarnessOpts::default()
        })
        .expect("a harness");
        h.update(crate::server::at_start);
        h.keys("C-x C-f notes.txt RET x C-x C-s");
        h.advance(Duration::from_millis(250));
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        h.keys("C-/");
        assert_eq!(h.buffer("notes.txt"), "notes\n");
        let mut reply = h.update(|cx| {
            assert!(ned_core::files::marks::unsaved(cx.editor()).is_empty());
            ned_core::server::ask_exit(cx).expect("requested")
        });
        h.advance(Duration::from_millis(250));
        assert!(reply.try_recv().is_err(), "the saved version can still move");
        release.notify_one();
        h.settle();
        reply.try_recv().expect("answered").expect("copied");
        assert_eq!(h.fixture().read("notes.txt").as_deref(), Some("xnotes\n"));
        let root = h.update(|cx| ned_core::files::recover::root(cx.editor()).unwrap());
        let dir = fs::read_dir(root).unwrap().next().unwrap().unwrap().path();
        assert_eq!(fs::read_to_string(dir.join("01-notes.txt")).unwrap(), "notes\n");
    }

    #[test]
    fn only_keys_after_the_ui_takes_each_exit_question_can_answer_it() {
        let mut h = Harness::new(HarnessOpts {
            files: vec![("notes.txt".into(), "notes\n".into())],
            ..HarnessOpts::default()
        })
        .unwrap();
        h.update(crate::server::at_start);
        h.keys("C-x C-f notes.txt RET x").settle();
        h.hold_snapshots(true).send(ned_display::UiMsg::Lifecycle(
            ned_display::LifecycleEvent::QuitRequested {
                source: ned_display::QuitSource::Menu,
            },
        ));
        h.keys("n y");
        assert!(question(&mut h).starts_with("Save file "));
        h.hold_snapshots(false).settle();
        h.hold_snapshots(true).keys("n").keys("y");
        assert!(question(&mut h).contains("exit anyway?"));
        assert!(!leaves(&mut h));
        h.hold_snapshots(false).settle().keys("n").settle();
        assert_eq!(question(&mut h), "");
        assert_eq!(h.buffer("notes.txt"), "xnotes\n");
    }

    #[test]
    fn an_exit_asks_when_the_save_it_waited_for_fails() {
        let (mut h, release) = leaving_during_a_save("editor.exit");
        h.fixture().write("theirs.txt", "theirs\n").expect("another file");
        let (theirs, notes) = (h.fixture().path("theirs.txt"), h.fixture().path("notes.txt"));
        fs::rename(theirs, notes).expect("replaced");
        release.notify_one();
        h.settle();
        assert!(!leaves(&mut h), "{}", h.buffer("Messages"));
        assert_eq!(h.fixture().read("notes.txt").as_deref(), Some("theirs\n"));
        let question = question(&mut h);
        assert!(
            question.starts_with("Save file ") && question.contains("notes.txt"),
            "{question}"
        );
        h.keys("n").keys("y").settle();
        assert!(leaves(&mut h), "now it was agreed\n{}", h.buffer("Messages"));
    }

    #[test]
    fn an_exit_waits_for_a_write_begun_during_its_questions() {
        let (services, writes, release) = pause_first_write();
        let mut h = Harness::new(HarnessOpts {
            files: vec![("notes.txt".into(), "notes\n".into())],
            services,
            ..HarnessOpts::default()
        })
        .expect("a harness");
        h.update(crate::server::at_start);
        h.keys("C-x C-f notes.txt RET").type_text("new ");
        h.keys("M-x editor.exit RET");
        assert!(question(&mut h).starts_with("Save file "), "{}", question(&mut h));
        let other = h.fixture().path("other.txt");
        h.update(move |cx| {
            cx.spawn(
                ned_core::runtime::TaskScope::Detached,
                "another writer",
                move |core| {
                    Box::pin(async move {
                        let request = ned_core::files::save::request(&core, Expect::Any).expect("free");
                        let written = ned_core::files::save::write_file(
                            &core,
                            &other,
                            Bytes::from_static(b"other\n"),
                            request,
                        );
                        written.await.expect("written");
                    })
                },
            );
        });
        h.advance(Duration::from_millis(50));
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        h.keys("n").keys("y");
        h.advance(Duration::from_millis(250));
        assert!(!leaves(&mut h), "it waits\n{}", h.buffer("Messages"));
        release.notify_one();
        h.settle();
        assert_eq!(h.fixture().read("other.txt").as_deref(), Some("other\n"));
        assert!(question(&mut h).starts_with("Save file "), "and asks again");
        h.keys("n").keys("y").settle();
        assert!(leaves(&mut h), "{}", h.buffer("Messages"));
    }

    /// Hex views can write files outside the text buffer save path.
    #[test]
    fn leaving_ned_waits_for_the_other_writers_too() {
        for command in ["editor.exit", "server.restart"] {
            let (services, writes, release) = pause_first_write();
            let mut h = Harness::new(HarnessOpts {
                files: vec![("bytes.bin".into(), "0".into())],
                services,
                ..HarnessOpts::default()
            })
            .expect("a harness");
            h.update(crate::server::at_start);
            h.keys("M-x hex.find_file RET bytes.bin RET").settle();
            h.keys("4 C-x C-s");
            h.advance(Duration::from_millis(250));
            assert_eq!(writes.load(Ordering::SeqCst), 1);
            h.keys(&format!("M-x {command} RET"));
            h.advance(Duration::from_millis(250));
            assert!(!leaves(&mut h), "{command} waits\n{}", h.buffer("Messages"));
            release.notify_one();
            h.settle();
            agree(&mut h, command);
            assert!(leaves(&mut h), "{command} goes on\n{}", h.buffer("Messages"));
            assert_eq!(h.fixture().read("bytes.bin").as_deref(), Some("@"));
        }
    }

    #[test]
    fn committing_restart_stops_the_next_deletion_before_feature_shutdown() {
        use ned_dir::ops::{self, Item, Kind, Op};

        let (services, writes, release) = pause_first_write();
        let mut h = Harness::new(HarnessOpts {
            files: vec![("a".into(), "first".into()), ("b".into(), "second".into())],
            services,
            ..Default::default()
        })
        .expect("a harness");
        h.update(crate::server::at_start);
        let items = ["a", "b"].map(|name| Item {
            from: h.fixture().path(name),
            to: None,
        });
        let mut op = Op::new(Kind::Delete, items.into(), None, "Delete pair".into());
        op.seen = op
            .items
            .iter()
            .map(|item| {
                ned_platform::fs::local::entry_id(&item.from)
                    .map(|id| (id, None))
                    .map_err(|err| err.to_string())
            })
            .collect();
        h.update(|cx| ops::enqueue(cx, op));
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        h.keys("M-x server.restart RET").settle();
        assert!(question(&mut h).contains("Stop it and restart?"));
        h.keys("y").settle();
        assert!(leaves(&mut h));
        // The harness leaves the exit sequence (including the final session save) pending.
        release.notify_one();
        h.settle();
        assert!(!h.update(|cx| ops::busy(cx.editor())));
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert!(!h.path("a").exists());
        assert_eq!(h.fixture().read("b").as_deref(), Some("second"));
    }

    #[test]
    fn quitting_an_exit_or_restart_while_a_save_writes_stays_in_ned() {
        for command in ["editor.exit", "server.restart"] {
            let (mut h, release) = leaving_during_a_save(command);
            h.keys("C-g");
            release.notify_one();
            h.settle();
            assert!(!leaves(&mut h), "{}", h.buffer("Messages"));
            assert!(!h.update(|cx| ned_core::server::restart_underway(cx.editor())));
            assert_eq!(question(&mut h), "", "and asks nothing more");
            assert_eq!(h.fixture().read("notes.txt").as_deref(), Some("new notes\n"));
        }
    }

    #[test]
    fn a_restart_is_refused_when_text_was_typed_while_it_waited() {
        for open in ["M-x file.new RET", "C-x C-f other.txt RET"] {
            let (mut h, release) = leaving_during_a_save("server.restart");
            h.keys(open).type_text("late ");
            release.notify_one();
            h.settle();
            assert!(!leaves(&mut h), "{open}\n{}", h.buffer("Messages"));
            assert!(
                h.buffer("Messages")
                    .contains("Buffers changed. Try restarting again"),
                "{open}"
            );
            assert_eq!(h.fixture().read("notes.txt").as_deref(), Some("new notes\n"));
        }
    }

    #[test]
    fn a_restart_keeps_hex_edits_made_before_or_during_a_save() {
        let (mut h, release) = leaving_during_a_save("server.restart");
        h.keys("M-x hex.find_file RET other.txt RET");
        h.advance(Duration::from_millis(250));
        h.keys("4");
        release.notify_one();
        h.settle();
        assert!(!leaves(&mut h), "{}", h.buffer("Messages"));
        assert!(
            h.buffer("Messages")
                .contains("Buffers changed. Try restarting again")
        );
        h.keys("M-x server.restart RET").settle();
        assert!(!leaves(&mut h), "{}", h.buffer("Messages"));
        assert!(
            h.buffer("Messages")
                .contains("Save or close hex views before restarting")
        );
        assert!(h.buffer("other.txt (hex)").starts_with("00000000: 4f"));
        assert_eq!(h.fixture().read("other.txt").as_deref(), Some("other\n"));
    }
}
