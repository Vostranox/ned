// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Time the first popup rows after the idle delay and the extra cost per key.
//! The bench reports the slowest of five rounds. The first starts with no buffer scanned.
//! The third `x` triggers an inline scan even though no generated word starts with `xxx`.
//! Negative latency deltas can reflect timing noise.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::time::{Duration, Instant};

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::budget::bench_report;
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::value::Value;

const CORPUS_BYTES: usize = 10 << 20;
const BUFFERS: usize = 8;
const KEYS: usize = 400;

struct Words(u64);

impl Words {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn text(&mut self, bytes: usize) -> String {
        const SYLLABLES: [&str; 16] = [
            "for", "mat", "est", "ion", "con", "tex", "ver", "ser", "pro", "cess", "han", "dle", "re",
            "turn", "val", "ue",
        ];
        let mut out = String::with_capacity(bytes + 64);
        let mut n = 0;
        while out.len() < bytes {
            for _ in 0..2 + self.next() % 3 {
                out.push_str(SYLLABLES[(self.next() % SYLLABLES.len() as u64) as usize]);
            }
            n += 1;
            out.push(if n % 10 == 0 { '\n' } else { ' ' });
        }
        out
    }
}

fn set_option(h: &mut Harness, name: &'static str, value: Value) {
    h.run("bench.option", move |core| async move {
        let id = core
            .read(|r| r.editor().reg.options.id(name))
            .expect("free")
            .expect("the option exists");
        core.set_option(id, ned_core::option::OptScope::Global, value)
            .await
            .expect("set");
    })
    .expect("set at once");
}

fn editor(buffers: usize) -> Harness {
    let mut h = Harness::new(HarnessOpts::default()).expect("the harness starts");
    let mut words = Words(0x2545_f491_4f6c_dd1d);
    let texts: Vec<String> = (0..buffers).map(|_| words.text(CORPUS_BYTES / buffers)).collect();
    h.update(move |cx| {
        let ed = cx.editor();
        let mode = ed.reg.modes.id("text").expect("text mode");
        let mut last = None;
        for (i, text) in texts.into_iter().enumerate() {
            let spec = BufferSpec::new(&format!("words{i}.txt"), BufferKind::Scratch)
                .with_text(ned_text::Text::from(text.as_str()));
            let b = ed.create_buffer(spec);
            if let Some(buffer) = ed.buffers.get_mut(b) {
                buffer.major = mode;
            }
            last = Some(b);
        }
        let view = ed
            .focused_frame()
            .and_then(|f| ed.focused_view(f))
            .expect("a window");
        let b = last.expect("a buffer");
        ed.show_buffer(view, b);
        let end = ed.buffers.get(b).map_or(0, |b| b.text().len());
        if let Some(v) = ed.views.get_mut(view) {
            v.sels = ned_text::SelectionSet::new(end);
        }
    });
    h
}

fn popup_rows(h: &Harness) -> usize {
    h.core()
        .read(|r| {
            let ed = r.editor();
            ed.buffers
                .by_name("completion-popup")
                .and_then(|b| ed.buffers.get(b))
                .map_or(0, |b| usize::try_from(b.text().line_count()).unwrap_or(0))
        })
        .unwrap_or(0)
}

fn slowest_first_rows(h: &mut Harness) -> f64 {
    set_option(h, "completion.auto", Value::from("popup"));
    let mut slowest = Duration::ZERO;
    for round in 0..5 {
        h.type_text(" for");
        // The idle delay is virtual, so only the work after it counts toward wall time.
        let start = Instant::now();
        h.advance(Duration::from_millis(200));
        while popup_rows(h) == 0 && start.elapsed() < Duration::from_secs(5) {
            h.settle();
        }
        slowest = slowest.max(start.elapsed());
        assert!(popup_rows(h) > 0, "round {round}: the popup opened");
        h.keys("C-g");
    }
    set_option(h, "completion.auto", Value::from("off"));
    slowest.as_secs_f64() * 1e3
}

fn per_key(h: &mut Harness, value: &'static str) -> (Vec<Duration>, Vec<Duration>) {
    let mut run = |value: &str| -> Vec<Duration> {
        set_option(h, "completion.auto", Value::from(value));
        let mut times = Vec::with_capacity(KEYS);
        for i in 0..KEYS {
            let key = if i % 4 == 3 { " " } else { "x" };
            let start = Instant::now();
            h.type_text(key);
            times.push(start.elapsed());
        }
        times.sort_unstable();
        set_option(h, "completion.auto", Value::from("off"));
        times
    };
    let off = run("off");
    let on = run(value);
    (off, on)
}

fn p99(t: &[Duration]) -> f64 {
    t[t.len() * 99 / 100].as_secs_f64() * 1e3
}

fn mean_us(t: &[Duration]) -> f64 {
    t.iter().sum::<Duration>().as_secs_f64() * 1e6 / t.len() as f64
}

#[test]
#[ignore = "bench: cargo xtask bench --report B45"]
fn b45_auto_popup() {
    let mut h = editor(BUFFERS);
    bench_report("B45", "first_rows_after_delay", slowest_first_rows(&mut h), "ms");
    let mut one = editor(1);
    bench_report("B45", "first_rows_one_buffer", slowest_first_rows(&mut one), "ms");
    drop(one);
    let (off, on) = per_key(&mut h, "popup");
    bench_report("B45", "key_p99_delta", p99(&on) - p99(&off), "ms");
    bench_report("B45", "trigger_core_per_key", mean_us(&on) - mean_us(&off), "us");
    let (off, on) = per_key(&mut h, "inline");
    bench_report("B45", "ghost_first_show", p99(&on) - p99(&off), "ms");
}
