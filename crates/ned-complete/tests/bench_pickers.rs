// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Time each key through filtering, matching and writing the rows. Report the largest per-key median.
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the bench writes its tree on the test's thread, not the core's"
)]

use std::path::Path;
use std::time::{Duration, Instant};

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::budget::bench_report;
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::value::Value;

const FILES: usize = 100_000;
const TYPED: [&str; 3] = ["widget png", "lib py", "test"];
const RUNS: usize = 3;

const ROOTS: [&str; 10] = [
    "share/icons/hicolor",
    "share/doc",
    "share/locale",
    "lib/python3.13/site-packages",
    "lib/python3.13/test",
    "include",
    "lib/x86_64-linux-gnu",
    "share/man/man3",
    "lib/node_modules",
    "share/texmf-dist/tex/latex",
];
const SYLLABLES: [&str; 24] = [
    "ka", "lib", "gtk", "wid", "get", "py", "con", "sole", "shi", "cp", "ng", "ui", "set", "test", "mo",
    "re", "da", "ta", "net", "ver", "ti", "co", "core", "readme",
];
const EXTENSIONS: [&str; 10] = [
    ".png", ".svg", ".py", ".pyc", ".h", ".so", ".html", ".mo", ".js", ".tex",
];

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

    fn path(&mut self, n: usize) -> String {
        let mut path = String::from(ROOTS[self.next(ROOTS.len())]);
        for _ in 0..self.next(3) {
            path.push('/');
            self.word(&mut path);
        }
        path.push('/');
        self.word(&mut path);
        path.push_str(&format!("{n}"));
        path.push_str(EXTENSIONS[self.next(EXTENSIONS.len())]);
        path
    }
}

fn tree(root: &Path) {
    let mut paths = Paths(0x2545_f491_4f6c_dd1d);
    for n in 0..FILES {
        let path = root.join(paths.path(n));
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
        std::fs::write(&path, b"").expect("a file");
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

fn clear(h: &mut Harness) {
    h.update(|cx| {
        let ed = cx.editor();
        let prompt = ed
            .focused_frame()
            .and_then(|f| ned_core::prompt::buffer::innermost(ed, f))
            .expect("the picker's prompt");
        ned_core::prompt::buffer::set_input(cx, prompt, "").expect("cleared");
    });
}

fn typing_run(root: &Path) -> Vec<Duration> {
    let mut h = Harness::new(HarnessOpts {
        cols: 240,
        rows: 58,
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    set_option(&mut h, "prompt.layout", Value::from("float"));
    let dir = root.to_path_buf();
    h.update(move |cx| {
        let ed = cx.editor();
        let b = ed.create_buffer(BufferSpec::new("bench", BufferKind::Scratch).in_dir(dir));
        let view = ed
            .focused_frame()
            .and_then(|f| ed.focused_view(f))
            .expect("a window");
        ed.show_buffer(view, b);
    });
    h.run("bench.keys", |core| async move {
        let vm = ned_lua::Vm::of(&core).expect("a VM");
        vm.eval(
            &core,
            "bench.lua",
            r#"ned.keymap.set("global", "<f5>", "file.find_here")"#,
        )
    })
    .expect("ran")
    .expect("bound");
    h.keys("<f5>");
    // The first query is untimed so the measured queries use the cached listing.
    h.type_text("zzz");
    clear(&mut h);
    let mut latencies = Vec::new();
    for query in TYPED {
        for c in query.chars() {
            let start = Instant::now();
            h.type_text(&c.to_string());
            latencies.push(start.elapsed());
        }
        clear(&mut h);
    }
    h.keys("C-g");
    latencies
}

#[test]
#[ignore = "bench: cargo xtask bench --report B11"]
fn b11_fd_key_100k() {
    let scratch = Harness::new(HarnessOpts::default()).expect("the harness starts");
    let root = scratch.path("usr");
    tree(&root);
    let runs: Vec<Vec<Duration>> = (0..RUNS).map(|_| typing_run(&root)).collect();
    let keys = runs[0].len();
    let slowest = (0..keys)
        .map(|key| {
            let mut times: Vec<Duration> = runs.iter().map(|run| run[key]).collect();
            times.sort_unstable();
            times[RUNS / 2]
        })
        .max()
        .map_or(0.0, |slowest| slowest.as_secs_f64() * 1e3);
    bench_report("B11", "picker_key_100k", slowest, "ms");
    // The tree lives in the first harness's private root, removed with it.
    drop(scratch);
}
