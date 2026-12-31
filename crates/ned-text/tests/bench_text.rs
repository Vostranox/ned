// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::hint::black_box;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_text::Text;

const LOAD_BYTES: usize = 100 << 20;

const RUNS: usize = 7;

fn source_text(bytes: usize) -> String {
    let words = [
        "fn", "let", "match", "self", "return", "impl", "pub", "struct", "x", "value", "ñandú", "日本",
    ];
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut text = String::with_capacity(bytes + 128);
    while text.len() < bytes {
        let width = 10 + (next() % 110) as usize;
        let start = text.len();
        while text.len() - start < width {
            text.push_str(words[(next() % words.len() as u64) as usize]);
            text.push(' ');
        }
        text.push('\n');
    }
    text
}

#[test]
#[ignore = "bench: cargo xtask bench --report B38"]
fn b38_load_100mb() {
    let source = source_text(LOAD_BYTES);
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|_| {
            let start = Instant::now();
            let text = Text::from(black_box(source.as_str()));
            let took = start.elapsed();
            assert_eq!(black_box(&text).len(), source.len());
            took
        })
        .collect();
    times.sort();
    bench_report("B38", "load_100mb", times[RUNS / 2].as_secs_f64() * 1e3, "ms");
}
