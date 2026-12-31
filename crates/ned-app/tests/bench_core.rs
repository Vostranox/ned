// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The benchmark thread blocks like the UI so spinning doesn't skew `perf-ab` counts.
//! Core time runs from input dispatch to publication of the snapshot showing it.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread prepares files and waits for the editor"
)]

mod common;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use common::insert_at_head;
use futures_util::future::LocalBoxFuture;
use ned_app::assemble::{self, AssemblyConfig, CoreParts, ServiceOverrides, UiParts};
use ned_app::headless::fixtures::Fixture;
use ned_app::headless::isolation::Isolation;
use ned_app::headless::keys::{self, Typed};
use ned_app::runtime;
use ned_base::budget::{bench_percentile as percentile, bench_report};
use ned_base::{BatchLimits, BufferId, CpuPool, InputSeq, Merge, PoolConfig, RealClock};
use ned_core::buffer::BufferSpec;
use ned_core::command::{Args, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::keymap::Binding;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::runtime::{BatchApply, CoreSender, Progress};
use ned_display::{
    CursorDraw, DisplayRow, InputEvent, InputOrigin, KeyboardOpts, LifecycleEvent, MapStop, MetricsTable,
    QuitSource, Run, Snapshot, TextSource, TextView, UiMsg, ViewContent, ViewSnap, chord_of, publish_channel,
};
use ned_text::Text;
use tokio::runtime::Runtime;
use tokio::task::LocalSet;

const COLS: u32 = 120;
const ROWS: u32 = 40;

const WAIT_LIMIT: Duration = Duration::from_secs(30);

const FILE: &str = "src/editor.rs";
const FILE_LINES: usize = 2_000;

struct Live {
    ui: UiParts,
    sender: CoreSender,
    woken: mpsc::Receiver<()>,
    shown: Arc<Snapshot>,
    next_seq: u64,
    core_thread: Option<thread::JoinHandle<()>>,
    services: Runtime,
    _fixture: Fixture,
    _isolation: Isolation,
}

impl Live {
    fn start(files: &[(&str, String)]) -> Live {
        assemble::init_process();
        let isolation = Isolation::new().expect("private directories");
        let files: Vec<(String, String)> = files
            .iter()
            .map(|(path, contents)| ((*path).to_owned(), contents.clone()))
            .collect();
        let fixture = Fixture::new(isolation.root(), &files).expect("the fixture is written");
        let services = runtime::services_runtime().expect("the services runtime starts");
        let (woke, woken) = mpsc::channel();
        let size_px = (COLS * 8, ROWS * 20);
        let config = AssemblyConfig {
            clock: Arc::new(RealClock),
            services_rt: services.handle().clone(),
            cpu: CpuPool::new(PoolConfig::for_machine()),
            dirs: isolation.dirs().clone(),
            cwd: fixture.dir().to_path_buf(),
            size_px,
            scale: 1.0,
            metrics: MetricsTable::fixed(8, 20, 15),
            wake_ui: Arc::new(move || {
                let _ = woke.send(());
            }),
            services: ServiceOverrides::default(),
        };
        let (core_parts, ui) = assemble::parts(config);
        isolation.isolate_children(&core_parts.services.env);
        let sender = core_parts.services.core.clone();
        let core_thread = thread::Builder::new()
            .name("ned-core".to_owned())
            .spawn(move || run_core(core_parts))
            .expect("the core thread starts");
        let mut live = Live {
            ui,
            sender,
            woken,
            shown: Arc::new(Snapshot::default()),
            next_seq: 1,
            core_thread: Some(core_thread),
            services,
            _fixture: fixture,
            _isolation: isolation,
        };
        let frame = live
            .call(|cx| cx.editor().focused_frame())
            .expect("the editor has a frame");
        live.ui.input.send(UiMsg::Resize {
            frame,
            size_px,
            scale: 1.0,
        });
        live.wait(|s| !s.frames.is_empty());
        live
    }

    fn call<R: Send + 'static>(&self, f: impl FnOnce(&mut Cx<'_>) -> R + Send + 'static) -> R {
        self.services
            .block_on(self.sender.call("bench", f))
            .expect("the core runs")
    }

    fn send(&mut self, typed: Typed) -> InputSeq {
        let seq = InputSeq(self.next_seq);
        self.next_seq += 1;
        let event = match typed {
            Typed::Key(key) => {
                let chord = chord_of(&key, &KeyboardOpts::default()).expect("the key has a chord");
                InputEvent::Key {
                    seq,
                    key,
                    chord,
                    interrupt: None,
                    bypassed: false,
                    origin: InputOrigin::Interactive,
                }
            }
            Typed::Text(text) => InputEvent::Text {
                seq,
                text: text.into_boxed_str(),
                source: TextSource::Ime,
            },
        };
        self.ui.input.send(UiMsg::Input(event));
        seq
    }

    fn timed_preedit(&mut self, text: &str, cursor: (u32, u32)) -> Duration {
        let seq = InputSeq(self.next_seq);
        self.next_seq += 1;
        self.ui.input.send(UiMsg::Input(InputEvent::Preedit {
            seq,
            text: Box::from(text),
            cursor: Some(cursor),
        }));
        core_time(&self.wait(|s| s.input_seq >= seq))
    }

    fn wait(&mut self, done: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
        loop {
            if self.ui.snapshots.pending() {
                self.shown = self.ui.snapshots.take();
            }
            if done(&self.shown) {
                return Arc::clone(&self.shown);
            }
            self.woken
                .recv_timeout(WAIT_LIMIT)
                .expect("the core publishes a snapshot in time");
        }
    }

    fn timed(&mut self, typed: Typed, done: impl Fn(&Snapshot) -> bool) -> Duration {
        let seq = self.send(typed);
        core_time(&self.wait(|s| s.input_seq >= seq && done(s)))
    }

    fn timed_keys(&mut self, spec: &str) -> Vec<Duration> {
        keys::presses(spec)
            .expect("a valid key description")
            .into_iter()
            .map(|key| self.timed(Typed::Key(key), |_| true))
            .collect()
    }

    fn timed_text(&mut self, text: &str) -> Vec<Duration> {
        keys::typing(text)
            .into_iter()
            .map(|typed| self.timed(typed, |_| true))
            .collect()
    }

    fn visit(&mut self, path: &str) {
        self.timed_keys("C-x C-f");
        self.timed_text(path);
        self.timed_keys("RET");
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        self.wait(|s| s.buffers.by_name(&name).is_some_and(|b| !b.text.is_empty()));
    }

    fn version(&self, b: BufferId) -> u64 {
        self.shown.buffers.get(b).map_or(0, |e| e.version.0)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.ui
            .input
            .send(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
                source: QuitSource::Ended,
            }));
        if let Some(core) = self.core_thread.take() {
            let result = core.join();
            if !thread::panicking() {
                result.expect("the core stopped cleanly");
            }
        }
    }
}

fn run_core(parts: CoreParts) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the core runtime starts");
    let local = LocalSet::new();
    let core = local
        .block_on(&rt, async { assemble::build_core(parts) })
        .expect("the editor assembles");
    local.block_on(&rt, core.run());
}

fn core_time(s: &Snapshot) -> Duration {
    Duration::from_micros(s.times.published.saturating_sub(s.times.core_start))
}

fn source() -> String {
    let words = [
        "let", "value", "index", "self", "match", "Some", "None", "row", "layout", "cache", "=", "+", "1",
        "&mut", "buffer", "text", "len()", "clone()", "?;",
    ];
    let mut state = 0x9e37_79b9_u32;
    let mut out = String::new();
    for line in 0..FILE_LINES {
        if line % 25 == 0 {
            out.push_str(&format!("\npub fn function_{line}(input: &str) -> usize {{\n"));
            continue;
        }
        out.push_str("    ");
        for _ in 0..(3 + line % 9) {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            out.push_str(words[state as usize % words.len()]);
            out.push(' ');
        }
        out.push_str(if line % 25 == 24 { "\n}\n" } else { "\n" });
    }
    out
}

/// Returns timings for all keys and for typed characters alone.
fn edit_session(live: &mut Live, lines: usize) -> (Vec<Duration>, Vec<Duration>) {
    let (mut all, mut typed) = (Vec::new(), Vec::new());
    all.extend(live.timed_keys("C-n C-n C-n C-e"));
    for i in 0..lines {
        let line = format!("\n    let value_{i} = buffer.text().len() + index;");
        let times = live.timed_text(&line);
        typed.extend(&times);
        all.extend(times);
        all.extend(live.timed_keys("DEL DEL C-b C-f"));
        let times = live.timed_text(";;");
        typed.extend(&times);
        all.extend(times);
        all.extend(live.timed_keys("C-p C-n C-a C-e"));
        if i % 8 == 7 {
            all.extend(live.timed_keys("C-/ C-n C-p C-e"));
        }
    }
    (all, typed)
}

/// Preedit and conversion sequence for "nihongo" from fcitx5 with Mozc.
fn compose_session(live: &mut Live, rounds: usize) -> Vec<Duration> {
    const PREEDITS: [(&str, u32); 7] = [
        ("ｎ", 3),
        ("に", 3),
        ("にｈ", 6),
        ("にほ", 6),
        ("にほｎ", 9),
        ("にほんｇ", 12),
        ("にほんご", 12),
    ];
    // Start mid-line and exclude the positioning keys from the composition timings.
    live.timed_keys("C-n C-a M-f");
    let mut times = Vec::new();
    for _ in 0..rounds {
        for (text, at) in PREEDITS {
            times.push(live.timed_preedit(text, (at, at)));
        }
        times.push(live.timed_preedit("日本語", (0, 9)));
        times.push(live.timed(Typed::Text("日本語".into()), |_| true));
    }
    times
}

fn mean(times: &[Duration]) -> Duration {
    let n = u32::try_from(times.len().max(1)).unwrap_or(u32::MAX);
    times.iter().sum::<Duration>() / n
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1e7).round() / 1e4
}

fn us(d: Duration) -> f64 {
    (d.as_secs_f64() * 1e8).round() / 1e2
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B2"]
fn b2_core_batch_per_key() {
    let mut live = Live::start(&[(FILE, source())]);
    live.visit(FILE);
    // Warm the caches.
    edit_session(&mut live, 4);
    let (all, typed) = edit_session(&mut live, 40);
    bench_report("B2", "core_batch_p50", ms(percentile(&all, 50)), "ms");
    bench_report("B2", "core_batch_p99", ms(percentile(&all, 99)), "ms");
    bench_report("B2", "slice_core_per_key", ms(mean(&typed)), "ms");
    let composing = compose_session(&mut live, 20);
    bench_report("B2", "preedit_p99", ms(percentile(&composing, 99)), "ms");
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B4"]
fn b4_publish() {
    // Make publication dominate startup in `perf-ab` instruction counts.
    const PUBLISHES: u32 = 200_000;
    let mut live = Live::start(&[(FILE, source())]);
    live.visit(FILE);
    let shown = live.wait(|_| true);
    let (publisher, subscriber) = publish_channel(Snapshot::default(), Arc::new(|| {}), Arc::new(|| {}));
    let mut took = Duration::ZERO;
    for seq in 0..PUBLISHES {
        let snapshot = Snapshot {
            seq: u64::from(seq),
            ..(*shown).clone()
        };
        let started = Instant::now();
        publisher.publish(snapshot);
        took += started.elapsed();
        // The UI takes every snapshot, so every publish wakes it, as while typing.
        drop(subscriber.take());
    }
    bench_report("B4", "publish", us(took / PUBLISHES), "us");
}

fn sync_insert(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    insert_at_head(cx, inv.view, "x")
}

fn async_insert(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        // Force the inline poll to return Pending with the gate still held.
        tokio::task::yield_now().await;
        core.update(|cx| insert_at_head(cx, inv.view, "x"))?
    })
}

fn define_inserts(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let unit = ed.units.open("bench");
    let mut reg = Registrar::new(ed, unit, OwnerClass::User);
    for (name, handler, key) in [
        ("bench.sync_insert", Handler::Sync(sync_insert), "<f5>"),
        ("bench.async_insert", Handler::Async(async_insert), "<f6>"),
    ] {
        reg.command(CommandDef::anywhere(name, "Inserts x.", handler))
            .expect("the bench command registers");
        reg.bind("global", key, Binding::command(name))
            .expect("the bench key binds");
    }
}

fn timed_edit(live: &mut Live, key: &str, b: BufferId) -> Duration {
    let before = live.version(b);
    let press = keys::presses(key).expect("a valid key").pop().expect("one press");
    live.timed(Typed::Key(press), move |s| {
        s.buffers.get(b).is_some_and(|e| e.version.0 > before)
    })
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B15"]
fn b15_gate_overhead() {
    const ROUNDS: usize = 400;
    let mut live = Live::start(&[]);
    live.call(define_inserts);
    let scratch = live
        .call(|cx| cx.editor().buffers.by_name("scratch"))
        .expect("the editor has scratch");
    let (mut sync, mut async_) = (Vec::new(), Vec::new());
    for round in 0..ROUNDS {
        sync.push(timed_edit(&mut live, "<f5>", scratch));
        async_.push(timed_edit(&mut live, "<f6>", scratch));
        if round % 60 == 59 {
            // Keep the line short, so both kinds redisplay the same text.
            live.timed_keys("RET");
        }
    }
    let overhead = percentile(&async_, 50).saturating_sub(percentile(&sync, 50));
    bench_report("B15", "gate_overhead", us(overhead), "us");
}

#[derive(Debug, Default)]
struct Lines {
    text: Vec<String>,
    done: Option<mpsc::Sender<()>>,
    applied: Option<Arc<AtomicU32>>,
}

impl Merge for Lines {
    fn merge(&mut self, later: Self) {
        self.text.extend(later.text);
        if later.done.is_some() {
            self.done = later.done;
        }
    }

    fn weight(&self) -> usize {
        self.text.len()
    }
}

fn append_lines(cx: &mut Cx<'_>, batch: &mut Lines) -> Progress {
    let n = batch.text.len().min(256);
    let text: String = batch.text.drain(..n).collect();
    if let Some(b) = cx.editor().buffers.by_name("bench-stream") {
        append(cx, b, &text);
        if let Some(count) = &batch.applied {
            let ed = cx.editor();
            ed.flush(b);
            count.store(
                ed.buffers.get(b).expect("the stream").text().line_count(),
                Ordering::Relaxed,
            );
        }
    }
    if batch.text.is_empty() {
        if let Some(done) = batch.done.take() {
            let _ = done.send(());
        }
        Progress::Done
    } else {
        Progress::More
    }
}

fn append(cx: &mut Cx<'_>, b: BufferId, text: &str) {
    if let Ok(mut tx) = cx.edit(b) {
        let end = tx.text().map_or(0, Text::len);
        let _ = tx.insert(end, text);
    }
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B29"]
fn b29_apply_and_batch_max() {
    let mut live = Live::start(&[(FILE, source())]);
    live.visit(FILE);
    edit_session(&mut live, 8);

    let output = live.call(|cx| cx.editor().create_buffer(BufferSpec::scratch("bench-output")));
    for i in 0..400 {
        let chunk: String = (0..20)
            .map(|j| format!("output {i}.{j}: compiling ned-core\n"))
            .collect();
        live.sender
            .apply("bench-output", move |cx| append(cx, output, &chunk));
    }
    live.call(|_| ());

    let sink = live.call(|cx| {
        cx.editor().create_buffer(BufferSpec::scratch("bench-stream"));
        let sender = cx.services().core.clone();
        let (sink, consumer) = BatchApply::new(&sender, "bench-stream", BatchLimits::ITEMS, append_lines);
        cx.attach_stream(consumer);
        sink
    });
    let count = Arc::new(AtomicU32::default());
    let (done, applied) = mpsc::channel();
    for i in 0..40 {
        let lines = (0..1_000).map(|j| format!("stream {i}.{j}\n")).collect();
        sink.push_blocking(Lines {
            text: lines,
            done: (i == 39).then(|| done.clone()),
            applied: Some(count.clone()),
        })
        .expect("the stream is open");
    }
    drop(sink);
    drop(done);
    applied.recv_timeout(WAIT_LIMIT).unwrap_or_else(|err| {
        panic!(
            "final batch: {err}, applied {} lines",
            count.load(Ordering::Relaxed)
        );
    });
    assert_eq!(count.load(Ordering::Relaxed), 40_000, "all stream lines applied");

    let (apply, batch) = live.call(|cx| {
        let core = cx.core();
        let oracle = core.stalls();
        (oracle.worst_apply(), oracle.worst_batch())
    });
    bench_report("B29", "apply_max", ms(apply), "ms");
    bench_report("B29", "core_batch_max", ms(batch), "ms");
}

/// Simulate a UI taking one snapshot per 60 Hz frame.
const FRAME: Duration = Duration::from_micros(16_667);

const B16_RUN: Duration = Duration::from_secs(3);

#[test]
#[ignore = "a bench: cargo xtask bench --report B16"]
fn b16_snapshots_per_frame() {
    let live = Live::start(&[]);
    let sink = live.call(|cx| {
        let ed = cx.editor();
        let b = ed.create_buffer(BufferSpec::scratch("bench-stream"));
        let view = ed
            .focused_frame()
            .and_then(|f| ed.focused_view(f))
            .expect("a window");
        ed.show_buffer(view, b);
        let sender = cx.services().core.clone();
        let (sink, consumer) = BatchApply::new(&sender, "bench-stream", BatchLimits::ITEMS, append_lines);
        cx.attach_stream(consumer);
        sink
    });
    let flooding = Arc::new(AtomicBool::new(true));
    let producer = {
        let flooding = Arc::clone(&flooding);
        thread::spawn(move || {
            for i in 0.. {
                let lines = (0..256).map(|j| format!("stream {i}.{j}\n")).collect();
                if !flooding.load(Ordering::Relaxed)
                    || sink
                        .push_blocking(Lines {
                            text: lines,
                            ..Default::default()
                        })
                        .is_err()
                {
                    break;
                }
            }
        })
    };
    let (mut first, mut last, mut frames) = (None, 0, 0_u32);
    let end = Instant::now() + B16_RUN;
    while Instant::now() < end {
        thread::sleep(FRAME);
        if live.ui.snapshots.pending() {
            let seq = live.ui.snapshots.take().seq;
            if first.is_none() {
                first = Some(seq);
            } else {
                frames += 1;
            }
            last = seq;
        }
    }
    flooding.store(false, Ordering::Relaxed);
    producer.join().expect("the producer ends");
    let published = last - first.expect("the stream published");
    assert!(frames > 0, "no frame took a snapshot");
    bench_report(
        "B16",
        "snapshots_per_frame",
        published as f64 / f64::from(frames),
        "snapshots",
    );
}

/// Assume no sharing with earlier snapshots.
fn view_bytes(view: &ViewSnap) -> usize {
    let content = match &view.content {
        ViewContent::Text(text) => text_view_bytes(text),
        ViewContent::Terminal(_) => 0,
    };
    arc_bytes::<ViewSnap>() + content + view.header.as_deref().map_or(0, row_bytes)
}

fn text_view_bytes(text: &TextView) -> usize {
    let cursors = if text.cursors.spilled() {
        text.cursors.capacity() * size_of::<CursorDraw>()
    } else {
        0
    };
    text.rows.capacity() * size_of::<Arc<DisplayRow>>()
        + text.rows.iter().map(|row| row_bytes(row)).sum::<usize>()
        + cursors
}

fn row_bytes(row: &DisplayRow) -> usize {
    arc_bytes::<DisplayRow>()
        + row.text.len()
        + size_of_val(&*row.runs)
        + row.gutter.as_ref().map_or(0, |g| g.text.len())
        + row.margin.as_deref().map_or(0, size_of_val)
        + row.map.stops.len() * size_of::<MapStop>()
}

/// Include both reference counts.
fn arc_bytes<T>() -> usize {
    2 * size_of::<usize>() + size_of::<T>()
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B17"]
fn b17_snapshot_per_view() {
    let mut live = Live::start(&[(FILE, source())]);
    live.visit(FILE);
    let shown = live.wait(|s| {
        s.frames
            .first()
            .and_then(|f| f.views.iter().find(|v| v.selected))
            .is_some_and(|v| matches!(&v.content, ViewContent::Text(t) if t.rows.len() > 30))
    });
    let view = shown.frames[0]
        .views
        .iter()
        .find(|v| v.selected)
        .expect("the selected window");
    // Count the selected window's mode line once per frame.
    let bar = shown.frames[0].mode_line.as_ref().map(|bar| &*bar.row);
    let bytes = view_bytes(view) + bar.map_or(0, row_bytes);
    if let ViewContent::Text(t) = &view.content {
        let sum = |part: fn(&DisplayRow) -> usize| t.rows.iter().map(|r| part(r)).sum::<usize>();
        println!(
            "b17_snapshot_per_view: {bytes} bytes; mode line {} bytes ({} runs, {} stops), view {} bytes; {} rows \
             (capacity {}) of {} bytes each; text {} bytes, {} runs of {} bytes, {} stops of {} bytes",
            bar.map_or(0, row_bytes),
            bar.map_or(0, |r| r.runs.len()),
            bar.map_or(0, |r| r.map.stops.len()),
            size_of::<ViewSnap>(),
            t.rows.len(),
            t.rows.capacity(),
            size_of::<DisplayRow>(),
            sum(|r| r.text.len()),
            sum(|r| r.runs.len()),
            size_of::<Run>(),
            sum(|r| r.map.stops.len()),
            size_of::<MapStop>(),
        );
    }
    bench_report("B17", "snapshot_per_view", bytes as f64 / 1e3, "KB");
}
