// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! B31 measures the longest core batch or task poll per preview move or page of collapsed rows.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the bench makes its fixture on its own thread, not on the core"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::budget::bench_report;
use ned_base::{BufferId, PoolConfig};
use ned_complete::preview::CACHED;
use ned_core::view::ops;

const RUNS: usize = 9;

const ENTRIES: usize = 10_000;

/// Fill the cache before timing moves so every new preview evicts one.
const FRESH: usize = 2 * CACHED + 2;

/// Match the preview head size.
const BIG: usize = 512 * 1024;

const DIRS: usize = 3_000;

const PAGES: usize = 20;

const ROWS: u16 = 60;

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Fixture {
        let path = std::env::temp_dir().join(format!("ned-bench-dirvish-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("a directory");
        Fixture(path)
    }

    fn files() -> Fixture {
        let fixture = Fixture::new("files");
        for i in 0..ENTRIES {
            fs::write(fixture.0.join(format!("file_{i:05}.txt")), format!("file {i}\n")).expect("a file");
        }
        let line = "fn main() { let answer = 42; println!(\"{answer}\"); }\n";
        let source = line.repeat(BIG / line.len());
        for i in 0..=FRESH {
            fs::write(fixture.0.join(format!("big_{i:02}.rs")), &source).expect("a source file");
        }
        fixture
    }

    fn chains() -> Fixture {
        let fixture = Fixture::new("chains");
        for i in 0..DIRS {
            let dir = fixture.0.join(format!("d{i:04}"));
            let dir = if i % 2 == 0 { dir } else { dir.join("only/deeper") };
            fs::create_dir_all(dir).expect("a directory");
        }
        fixture
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn worst(h: &mut Harness, step: impl FnOnce(&mut Harness)) -> Duration {
    h.core().stalls().reset_worst();
    step(h);
    let stalls = h.core().stalls();
    stalls.worst_batch().max(stalls.worst_poll())
}

/// Use real watches so the timings include the rescans triggered by new watches.
fn harness(rows: u16) -> Harness {
    let mut services = ned_app::headless::ext::services("dir");
    services.watch = Some(std::sync::Arc::new(|cx| {
        ned_platform::watch::WatchHub::start(cx.clock.clone()).expect("a live watch hub")
    }));
    Harness::new(HarnessOpts {
        cpu: Some(PoolConfig::for_machine()),
        services,
        rows,
        ..HarnessOpts::default()
    })
    .expect("a harness")
}

fn goto(h: &mut Harness, buf: BufferId, name: &str) {
    let at = h
        .core()
        .read(|r| {
            let b = r.editor().buffers.get(buf).expect("the listing");
            let text = b.text().slice(0..b.text().len()).to_string();
            text.find(&format!(" {name}\n")).expect("the file's line")
        })
        .expect("the core is free");
    h.update(|cx| {
        let ed = cx.editor();
        let view = ops::selected(ed, ed.frames.iter().next().expect("a frame").0).expect("a window");
        ed.views.get_mut(view).expect("its view").sels = ned_text::SelectionSet::new(at + 1);
    });
    h.settle();
}

fn previewed(h: &Harness) -> String {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let (_, frame) = ed.frames.iter().next().expect("a frame");
            let last = *frame.tab().expect("a tab").root.views().last().expect("a window");
            let buffer = ed.views.get(last).expect("the pane").buffer;
            ed.buffers.get(buffer).expect("its buffer").name().to_string()
        })
        .expect("the core is free")
}

fn listing(h: &mut Harness, dir: &Path) -> BufferId {
    let dir = dir.to_path_buf();
    let buf = h
        .update(|cx| ned_dir::buffer::open_dir(cx, &dir))
        .expect("a listing");
    h.settle();
    buf
}

fn preview_moves() -> (Vec<Duration>, Vec<Duration>) {
    let fixture = Fixture::files();
    let mut h = harness(24);
    let buf = listing(&mut h, &fixture.0);
    goto(&mut h, buf, "big_00.rs");
    h.keys("r").settle();
    assert_eq!(previewed(&h), "preview: big_00.rs");
    let fresh: Vec<Duration> = (1..=FRESH)
        .map(|i| {
            let time = worst(&mut h, |h| {
                h.keys("n").settle();
            });
            assert_eq!(previewed(&h), format!("preview: big_{i:02}.rs"));
            time
        })
        .skip(CACHED)
        .collect();
    let cached = (0..RUNS)
        .map(|round| {
            let key = if round % 2 == 0 { "p" } else { "n" };
            worst(&mut h, |h| {
                h.keys(key).settle();
            })
        })
        .collect();
    (cached, fresh)
}

fn collapse_pages() -> Vec<Duration> {
    let fixture = Fixture::chains();
    let mut h = harness(ROWS);
    h.update(|cx| {
        use ned_core::option::store::{self, SetRequest};
        use ned_core::option::{OptScope, Source};
        let option = cx.editor().reg.options.id("dir.collapse").expect("the option");
        let request = SetRequest {
            option,
            scope: OptScope::Global,
            value: Some(ned_core::value::Value::Bool(true)),
            source: Source::Session,
        };
        store::set_now(cx, request).expect("a boolean");
    });
    listing(&mut h, &fixture.0);
    (0..PAGES)
        .map(|_| {
            worst(&mut h, |h| {
                h.keys("C-v").settle();
            })
        })
        .collect()
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_dirvish_preview_follows_point() {
    let (cached, fresh) = preview_moves();
    let pages = collapse_pages();
    let most = |times: &[Duration]| times.iter().max().copied().unwrap_or_default();
    println!(
        "dirvish: the worst batch of a move onto a cached preview {:.3} ms (worst {:.3}), onto a 512 KiB Rust \
         file never previewed with the cache full {:.3} ms (worst {:.3}), of a page of collapsed chains {:.3} \
         ms (worst {:.3})",
        ms(median(cached.clone())),
        ms(most(&cached)),
        ms(median(fresh.clone())),
        ms(most(&fresh)),
        ms(median(pages.clone())),
        ms(most(&pages)),
    );
    bench_report("B31", "refresh", ms(median(cached)), "ms");
    bench_report("B31", "refresh", ms(median(fresh)), "ms");
    bench_report("B31", "refresh", ms(median(pages)), "ms");
}
