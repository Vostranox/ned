// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod common;

use std::hint::black_box;
use std::time::{Duration, Instant};

use common::TestCore;
use ned_base::budget::bench_report;
use ned_core::face::theme::{self, DEFAULT_THEME};
use ned_core::option::store::{self, SetRequest};
use ned_core::option::{OptScope, Source, opt};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::Value;

ned_core::declare_options! {
    /// Columns between tab stops.
    pub TAB_WIDTH: u32 = "bench.tab_width", default 4, scopes GLOBAL | MODE | BUFFER | VIEW;
}

const RUNS: usize = 7;

const READS: u32 = 2_000_000;

fn median(mut run: impl FnMut() -> Duration) -> Duration {
    let mut times: Vec<Duration> = (0..RUNS).map(|_| run()).collect();
    times.sort();
    times[RUNS / 2]
}

/// The first read finds the mode's value and warms the cache before timing.
#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_option_read() {
    let t = TestCore::new();
    let (buffer, view) = (t.scratch(), t.window());
    t.core
        .update(|cx| {
            let unit = cx.editor().units.open("bench");
            install_options(&mut Registrar::new(cx.editor(), unit, OwnerClass::User)).expect("registers");
            let ed = cx.editor();
            let id = ed.reg.options.id(TAB_WIDTH.name).expect("defined");
            let mode = ed.buffers.get(buffer).expect("scratch").major;
            store::set_now(
                cx,
                SetRequest {
                    option: id,
                    scope: OptScope::Mode(mode),
                    value: Some(Value::Int(8)),
                    source: Source::Session,
                },
            )
            .expect("set");
            let ed: &ned_core::Editor = cx.editor();
            assert_eq!(opt(ed, TAB_WIDTH, buffer, view), 8);
            let took = median(|| {
                let start = Instant::now();
                let mut sum = 0_u64;
                for _ in 0..READS {
                    sum += u64::from(opt(black_box(ed), TAB_WIDTH, black_box(buffer), black_box(view)));
                }
                black_box(sum);
                start.elapsed()
            });
            bench_report(
                "B25",
                "option_read",
                took.as_secs_f64() * 1e9 / f64::from(READS),
                "ns",
            );
        })
        .expect("free");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_theme_parse() {
    let source = theme::builtin(DEFAULT_THEME).expect("embedded");
    let took = median(|| {
        let start = Instant::now();
        let mut def = theme::parse(black_box(source), DEFAULT_THEME).expect("parses");
        if let Some(name) = &def.inherits {
            let parent = theme::parse(theme::builtin(name).expect("embedded parent"), name).expect("parses");
            def = parent.overlaid(def);
        }
        let took = start.elapsed();
        assert!(
            black_box(&def)
                .faces
                .iter()
                .any(|(name, _)| &**name == "syntax-function-call")
        );
        took
    });
    bench_report("B25", "theme_parse", took.as_secs_f64() * 1e3, "ms");
}
