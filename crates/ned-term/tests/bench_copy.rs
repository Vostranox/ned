// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread plays the UI and waits for a real program, never on the core"
)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ned_app::headless::Harness;
use ned_base::BufferId;
use ned_base::budget::{SpanId, bench_report, observe};
use ned_display::TermState;
use ned_platform::thread_cpu_time;
use ned_term::manager::{self, Placement, TermKind, TermSpec};
use ned_term::pty_handler::resize_now;
use ned_term::record::TerminalShared;
use ned_term::text::TermText;
use ned_vt::{GridRefId, ScreenPoint, TermSize, TerminalBackend};

/// Read the whole flood even after the last key to keep the instruction count comparable.
const FLOOD_BYTES: u64 = 1 << 30;

const FLOOD_END: &str = "ned-bench-flood-end";

/// The line the flood repeats: one row of the harness's grid.
const LINE: &str = "the quick brown fox jumps over the lazy dog, 0123456789 abcd";

/// The numbered rows printed before the trickle: more than the default scrollback keeps.
const HISTORY_ROWS: u32 = 250_000;

const KEYS: usize = 120;

const MOTIONS: [&str; 10] = ["e", "e", "c", "a", "d", ")", "a", "(", "c", "e"];

const SETUP_LIMIT: Duration = Duration::from_secs(300);

/// The flood rate the budget names, in MiB/s.
const BUDGET_RATE: f64 = 100.0;

/// Dispatch time in milliseconds includes copy mode refreshes and waits for the engine lock.
static DISPATCHES: Mutex<Vec<f64>> = Mutex::new(Vec::new());

fn percentile(mut values: Vec<f64>, p: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    let at = ((values.len() as f64 - 1.0) * p).round() as usize;
    values.get(at).copied().unwrap_or(0.0)
}

fn take_dispatches() -> Vec<f64> {
    std::mem::take(&mut *DISPATCHES.lock().expect("the dispatch times"))
}

fn harness(bench: &str) -> Harness {
    let mut h = common::harness();
    assert!(common::engine(&mut h), "{bench} requires the terminal engine");
    common::copy_keys(&h);
    observe(
        SpanId::InputDispatch,
        Box::new(|took| {
            if let Ok(mut times) = DISPATCHES.lock() {
                times.push(took.as_secs_f64() * 1e3);
            }
        }),
    );
    h
}

fn spawn(h: &mut Harness, name: &str, script: &str) -> (BufferId, Arc<TerminalShared>) {
    let spec = TermSpec {
        name: Arc::from(name),
        kind: TermKind::Command,
        argv: ned_platform::test_tools::posix_argv(&["/bin/sh", "-c", script]),
        cwd: h.fixture().dir().to_path_buf(),
        env: common::posix_env(),
        placement: Placement::Window,
        state: TermState::Char,
        follow: false,
    };
    let b = h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
    let shared = h
        .update(|cx| manager::terminal(cx.editor(), b))
        .expect("the terminal");
    assert!(
        usize::from(shared.size().cols) > LINE.len() + 8,
        "a line is one row"
    );
    (b, shared)
}

/// Losing the first tracked row tells us the flood has started pruning scrollback.
fn fill_scrollback(h: &mut Harness, shared: &TerminalShared) -> u64 {
    let started = Instant::now();
    let first = shared
        .with_backend(|vt| vt.track(ScreenPoint { row: 0, col: 0 }))
        .expect("the first row");
    while shared.with_backend(|vt| vt.resolve(first)).is_some() && started.elapsed() < SETUP_LIMIT {
        h.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        shared.with_backend(|vt| vt.resolve(first)).is_none(),
        "scrollback did not fill in time"
    );
    shared.with_backend(|vt| vt.untrack(first));
    shared.with_backend(|vt| vt.scrollbar().total)
}

fn flood_ended(shared: &TerminalShared) -> bool {
    shared.with_backend(|vt| {
        let total = u32::try_from(vt.scrollbar().total).unwrap_or(u32::MAX);
        let mut row = total.saturating_sub(u32::from(vt.size().rows));
        let mut text = String::new();
        // One read ends with the storage page, which can be in the middle of the screen.
        while row < total {
            match vt.read_plain_rows(row..total, false, &mut text) {
                Ok(read) if read > 0 => row += read,
                _ => return false,
            }
        }
        text.contains(FLOOD_END)
    })
}

/// Poll infrequently so differences in wall time have little effect on instruction counts.
fn flood_read(h: &mut Harness, b: BufferId, shared: &TerminalShared) -> Duration {
    h.update(|cx| manager::set_state(cx, b, TermState::Char))
        .expect("char state");
    let started = Instant::now();
    while !flood_ended(shared) {
        assert!(
            started.elapsed() < SETUP_LIMIT,
            "the flood was not read in {SETUP_LIMIT:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
        h.settle();
    }
    started.elapsed()
}

/// Cancelling isearch leaves the history read running off the core.
fn copy_and_read(h: &mut Harness, b: BufferId) {
    h.keys("M-m [");
    h.keys("C-r");
    h.keys("C-g");
    assert_eq!(
        h.update(|cx| manager::state(cx.editor(), b)),
        Some(TermState::Copy)
    );
}

fn read_whole(h: &mut Harness, b: BufferId) {
    let read = h.wait_for(
        |h| {
            h.core()
                .read(|r| {
                    let buffer = r.editor().buffers.get(b)?;
                    let text = buffer.ext.get::<Arc<TermText>>()?;
                    text.materialized_seq(buffer.text())
                })
                .ok()
                .flatten()
                .is_some()
        },
        SETUP_LIMIT,
    );
    assert!(read.is_ok(), "the history was not read within {SETUP_LIMIT:?}");
}

fn text_bytes(h: &mut Harness, b: BufferId) -> usize {
    h.update(|cx| cx.editor().buffers.get(b).map_or(0, |buf| buf.text().len()))
}

fn mark_last_row(shared: &TerminalShared) -> Option<(GridRefId, u64)> {
    shared.with_backend(|vt| {
        let total = vt.scrollbar().total;
        let row = u32::try_from(total.checked_sub(1)?).ok()?;
        Some((vt.track(ScreenPoint { row, col: 0 }).ok()?, total))
    })
}

/// The mark moves up by the number of rows pruned, which the growth in row count misses.
fn rows_since(shared: &TerminalShared, mark: (GridRefId, u64)) -> u64 {
    let (id, total_then) = mark;
    shared.with_backend(|vt| {
        let total = vt.scrollbar().total;
        let row_then = total_then.saturating_sub(1);
        let moved = vt
            .resolve(id)
            .map_or(row_then, |p| row_then.saturating_sub(u64::from(p.row)));
        vt.untrack(id);
        moved + total.saturating_sub(total_then)
    })
}

struct Typed {
    /// Per key: the wall time of its dispatches on the core, in ms.
    wall: Vec<f64>,
    /// Per key: the core thread's CPU time, in ms.
    cpu: Vec<f64>,
    rows: u64,
    took: Duration,
}

impl Typed {
    fn describe(&self) -> String {
        format!(
            "wall time on the core median {:.3} ms, 99th percentile {:.3} ms; CPU time median {:.3} ms, \
             99th percentile {:.3} ms",
            percentile(self.wall.clone(), 0.5),
            percentile(self.wall.clone(), 0.99),
            percentile(self.cpu.clone(), 0.5),
            percentile(self.cpu.clone(), 0.99)
        )
    }
}

fn type_motions(h: &mut Harness, shared: &TerminalShared) -> Typed {
    let (mut wall, mut cpu) = (Vec::with_capacity(KEYS), Vec::with_capacity(KEYS));
    let mut rows = 0u64;
    let started = Instant::now();
    for key in MOTIONS.iter().cycle().take(KEYS) {
        if shared.exited() || flood_ended(shared) {
            break;
        }
        let mark = mark_last_row(shared);
        take_dispatches();
        let before = thread_cpu_time().expect("a thread CPU clock");
        h.keys(key);
        let after = thread_cpu_time().expect("a thread CPU clock");
        wall.push(take_dispatches().iter().sum::<f64>());
        cpu.push((after - before).as_secs_f64() * 1e3);
        rows += mark.map_or(0, |mark| rows_since(shared, mark));
    }
    Typed {
        wall,
        cpu,
        rows,
        took: started.elapsed(),
    }
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B32"]
fn b32_copy_mode_key_during_a_flood() {
    const BENCH: &str = "b32_copy_mode_key_during_a_flood";
    let mut h = harness(BENCH);
    let (b, shared) = spawn(
        &mut h,
        "flood",
        &format!("yes '{LINE}' | head -c {FLOOD_BYTES}; printf '\\n{FLOOD_END}\\n'; exec sleep 3600"),
    );
    let rows = fill_scrollback(&mut h, &shared);
    copy_and_read(&mut h, b);
    let read = text_bytes(&mut h, b);
    let typed = type_motions(&mut h, &shared);
    let flood = flood_read(&mut h, b, &shared);
    let count = typed.wall.len();
    let bytes = typed.rows * (LINE.len() as u64 + 1);
    let rate = bytes as f64 / f64::from(1 << 20) / typed.took.as_secs_f64();
    println!(
        "{BENCH}: {count} keys in {:.2} s over a history of {rows} rows ({} KiB of text read), the flood at \
         {rate:.0} MiB/s meanwhile: {}",
        typed.took.as_secs_f64(),
        read >> 10,
        typed.describe()
    );
    println!(
        "{BENCH}: the whole flood read {:.1} s after the keys",
        flood.as_secs_f64()
    );
    assert!(
        count >= KEYS / 2,
        "the flood ended after {count} keys: too short to measure"
    );
    if rate >= BUDGET_RATE {
        bench_report("B32", "copy_mode_key_flood", percentile(typed.wall, 0.99), "ms");
    } else {
        println!(
            "{BENCH}: the flood ran below the budget's {BUDGET_RATE:.0} MiB/s on this machine: no B32 value \
             from this run"
        );
    }
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B32"]
fn b32_copy_mode_key_over_a_read_history() {
    const BENCH: &str = "b32_copy_mode_key_over_a_read_history";
    let mut h = harness(BENCH);
    let script =
        format!("seq -f 'row %06g {LINE}' 1 {HISTORY_ROWS}; while :; do echo tick; sleep 0.005; done");
    let (b, shared) = spawn(&mut h, "history", &script);
    let rows = fill_scrollback(&mut h, &shared);
    copy_and_read(&mut h, b);
    read_whole(&mut h, b);
    let bytes = text_bytes(&mut h, b);
    let typed = type_motions(&mut h, &shared);
    println!(
        "{BENCH}: {} keys over a history of {rows} rows, every row read ({} KiB of text), {} rows coming \
         meanwhile: {}",
        typed.wall.len(),
        bytes >> 10,
        typed.rows,
        typed.describe()
    );
    assert_eq!(typed.wall.len(), KEYS, "the program ended early");
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B32"]
fn b32_reflow_in_copy_mode() {
    const BENCH: &str = "b32_reflow_in_copy_mode";
    let mut h = harness(BENCH);
    let script = format!("seq -f 'row %06g {LINE}' 1 100000; echo {FLOOD_END}; exec sleep 3600");
    let (b, shared) = spawn(&mut h, "reflow", &script);
    let started = Instant::now();
    while !flood_ended(&shared) {
        assert!(started.elapsed() < SETUP_LIMIT, "the rows were not printed");
        h.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
    copy_and_read(&mut h, b);
    read_whole(&mut h, b);
    let (reader, text) = h.update(|cx| {
        let buffer = cx.editor().buffers.get(b).expect("the buffer");
        let reader = Arc::clone(buffer.ext.get::<Arc<TermText>>().expect("the materializer"));
        (reader, buffer.text().clone())
    });
    let size = shared.size();
    let to = TermSize::new(size.cols * 3 / 4, size.rows, size.cell_width, size.cell_height);
    let worker = {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || resize_now(&shared, to))
    };
    // This thread is the core: it asks for facts of the text, which take the materializer's lock.
    let mut waited = Duration::ZERO;
    while !worker.is_finished() {
        let asked = Instant::now();
        let _seq = reader.materialized_seq(&text);
        waited = waited.max(asked.elapsed());
    }
    let reflow = worker.join().expect("the worker").expect("a resize");
    let resized = Instant::now();
    let lines = text.line_count();
    let carried = h.wait_for(
        |h| {
            let lines_now = h
                .core()
                .read(|r| r.editor().buffers.get(b).map_or(0, |buf| buf.text().line_count()));
            lines_now.is_ok_and(|now| now > lines)
        },
        SETUP_LIMIT,
    );
    assert!(carried.is_ok(), "the text did not follow the reflow");
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    println!(
        "{BENCH}: {lines} rows reflowed in {:.1} ms; the core waited {:.1} ms at most; the text of the new \
         width came {:.0} ms later",
        ms(reflow.reflow),
        ms(waited),
        ms(resized.elapsed())
    );
    bench_report("B32", "reflow_100k_copy_mode", ms(reflow.reflow), "ms");
    bench_report(
        "B32",
        "core_wait_reflow",
        ms(waited.saturating_sub(reflow.reflow)),
        "ms",
    );
}
