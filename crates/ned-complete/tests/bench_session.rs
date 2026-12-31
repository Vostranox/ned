// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Measure from the input change through publication of the frame.
//! Polling the core during matching would inflate the instruction counts used by `perf-ab`.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::CancelToken;
use ned_base::PromptId;
use ned_base::budget::bench_report;
use ned_complete::presenter::Layout;
use ned_complete::session::{self, SessionSpec, SortOrder, pick};
use ned_complete::source::inproc::{InProcSource, ProduceFn};
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, Category, SourceRequest};
use ned_core::prompt::Asker;

/// `,usi` exercises the slow initialism case.
const TYPED: [&str; 4] = ["share icons png", "lib py !test", "~shicpng", ",usi"];
const RUNS: usize = 3;
const POLL: Duration = Duration::from_micros(100);
const ANSWER_LIMIT: Duration = Duration::from_secs(30);

const ROOTS: [&str; 10] = [
    "/usr/share/icons/hicolor",
    "/usr/share/doc",
    "/usr/share/locale",
    "/usr/lib/python3.13/site-packages",
    "/usr/lib/python3.13/test",
    "/usr/include",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/share/man/man3",
    "/usr/lib/node_modules",
    "/usr/share/texmf-dist/tex/latex",
];
const SYLLABLES: [&str; 30] = [
    "ka", "lib", "gtk", "wid", "get", "py", "con", "sole", "shi", "cp", "ng", "ui", "set", "test", "mo",
    "re", "da", "ta", "net", "x", "q", "ver", "ti", "co", "Py", "Gtk", "Qt", "Core", "X", "README",
];
const SIZES: [&str; 6] = ["16x16", "22x22", "48x48", "scalable", "256x256", "apps"];
const EXTENSIONS: [&str; 12] = [
    ".png", ".svg", ".py", ".pyc", ".h", ".so", ".html", ".mo", ".gz", ".js", ".tex", "",
];

/// Deterministic paths (xorshift) using the roots and syllables of `ned-match`'s bench.
struct Paths(u64);

impl Paths {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn word(&mut self, out: &mut String) {
        for _ in 0..1 + self.next(3) {
            out.push_str(SYLLABLES[self.next(SYLLABLES.len())]);
        }
    }

    fn path(&mut self) -> String {
        let mut path = String::from(ROOTS[self.next(ROOTS.len())]);
        if path.contains("icons") {
            path.push('/');
            path.push_str(SIZES[self.next(SIZES.len())]);
        }
        for _ in 0..self.next(4) {
            path.push('/');
            self.word(&mut path);
        }
        path.push('/');
        self.word(&mut path);
        path.push_str(EXTENSIONS[self.next(EXTENSIONS.len())]);
        path
    }
}

fn spec(count: usize) -> SessionSpec {
    const BATCH_SIZE: usize = 4096;
    let produce: ProduceFn = Arc::new(move |_: &SourceRequest, sink: &CandidateSink| {
        let mut paths = Paths(0x2545_f491_4f6c_dd1d);
        let mut batch = Vec::with_capacity(BATCH_SIZE);
        for _ in 0..count {
            batch.push(Candidate::new(paths.path()));
            if batch.len() == BATCH_SIZE {
                let full = std::mem::replace(&mut batch, Vec::with_capacity(BATCH_SIZE));
                if sink.push_blocking(CandidateBatch(full)).is_err() {
                    return;
                }
            }
        }
        let _ = sink.push_blocking(CandidateBatch(batch));
    });
    let source = InProcSource::new("paths", Category::File, produce, false);
    SessionSpec {
        layout: Some(Layout::Picker),
        sort: SortOrder::Depth,
        ..SessionSpec::new("Fd: ", Rc::new(source))
    }
}

fn typing_run(count: usize) -> Vec<Duration> {
    let mut h = Harness::new(HarnessOpts {
        cols: 240,
        rows: 58,
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    let done = Rc::new(RefCell::new(false));
    let finished = Rc::clone(&done);
    h.run("bench.pick", move |core| async move {
        let asker = core
            .read(|r| Asker::focused(r.editor(), CancelToken::detached()))
            .expect("free")
            .expect("a frame");
        let _ = pick(&core, asker, spec(count)).await;
        *finished.borrow_mut() = true;
    });
    h.settle();
    let prompt = h.update(|cx| {
        let ed = cx.editor();
        ed.focused_frame()
            .and_then(|f| ned_core::prompt::buffer::innermost(ed, f))
            .expect("the picker's prompt")
    });
    let mut latencies = Vec::new();
    for query in TYPED {
        let mut typed = String::new();
        for c in query.chars() {
            typed.push(c);
            let start = Instant::now();
            enter(&mut h, prompt, typed.clone());
            latencies.push(start.elapsed());
        }
        enter(&mut h, prompt, String::new());
    }
    h.keys("C-g");
    assert!(*done.borrow(), "the picker closed");
    latencies
}

#[expect(
    clippy::disallowed_methods,
    reason = "the bench sleeps on the core's thread while only the matcher's threads work, so the harness does not spin"
)]
fn enter(h: &mut Harness, prompt: PromptId, input: String) {
    h.update(move |cx| {
        ned_core::prompt::buffer::set_input(cx, prompt, &input).expect("typed");
        session::follow(cx, prompt).expect("the picker's session");
        let deadline = Instant::now() + ANSWER_LIMIT;
        while !session::is_answered(cx.editor(), prompt) {
            assert!(Instant::now() < deadline, "the matcher answers {input:?}");
            std::thread::sleep(POLL);
        }
    });
}

/// The slowest key's median latency over [`RUNS`] runs, in milliseconds.
fn slowest_key(count: usize) -> f64 {
    let runs: Vec<Vec<Duration>> = (0..RUNS).map(|_| typing_run(count)).collect();
    let keys = runs[0].len();
    (0..keys)
        .map(|key| {
            let mut times: Vec<Duration> = runs.iter().map(|run| run[key]).collect();
            times.sort_unstable();
            times[RUNS / 2]
        })
        .max()
        .map_or(0.0, |slowest| slowest.as_secs_f64() * 1e3)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B11"]
fn b11_session_key_100k() {
    bench_report("B11", "picker_key_100k", slowest_key(100_000), "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B11"]
fn b11_session_key_600k() {
    bench_report("B11", "picker_key_600k", slowest_key(600_000), "ms");
}
