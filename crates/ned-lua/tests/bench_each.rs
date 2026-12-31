// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Time the entire `Harness::keys` call to include publication after all 1,000 edits.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

use std::time::Instant;

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::budget::bench_report;
use ned_core::buffer::BufferSpec;
use ned_lua::{UnitOptions, unit};
use ned_text::Text;

const BYTES: usize = 50 * 1024 * 1024;
const LINE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";

const CURSORS: usize = 1000;
const KEYS: usize = 11;

const CONFIG: &str = r#"
    local spacing = ...
    ned.command.define("bench.setup", {
      doc = "Put a cursor and a span at every spacing bytes.",
      run = function(cx)
        local heads = {}
        for i = 1, 1000 do
          local at = (i - 1) * spacing
          heads[i] = at
          cx.buffer:set_span(at, at + 1, { field = "cursor" })
        end
        cx.view:set_selections(heads)
        anchor = cx.buffer:anchor(math.floor(spacing / 2), "right")
      end,
    })
    ned.command.define("bench.each", {
      doc = "Read a span and an anchor at each cursor, then insert.",
      each = function(cx, sel)
        local span = cx.buffer:span_at(sel.head)
        if span and span.field == "cursor" and anchor.pos > 0 then
          sel:insert("x")
        end
      end,
    })
    ned.keymap.set("global", "<f5>", "bench.setup")
    ned.keymap.set("global", "<f6>", "bench.each")
"#;

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn length(h: &Harness) -> usize {
    h.core()
        .read(|r| {
            let ed = r.editor();
            ed.buffers
                .get(ed.buffers.by_name("bench")?)
                .map(|b| b.text().len())
        })
        .expect("the editor is free")
        .expect("the bench buffer exists")
}

#[test]
#[ignore = "bench: cargo xtask bench --report B36"]
fn b36_lua_each_1000_cursors() {
    let mut h = Harness::new(HarnessOpts::default()).expect("the harness starts");
    let text = LINE.repeat(BYTES / LINE.len());
    h.update(move |cx| {
        let ed = cx.editor();
        let b = ed.create_buffer(BufferSpec::scratch("bench").with_text(Text::from(text.as_str())));
        let view = ed
            .focused_view(ed.focused_frame().expect("a frame"))
            .expect("a view");
        ed.show_buffer(view, b);
    });
    let spacing = length(&h) / CURSORS;
    let source = CONFIG.replacen("local spacing = ...", &format!("local spacing = {spacing}"), 1);
    let report = unit::run_source(h.core(), "bench.lua", source.as_bytes(), &UnitOptions::startup());
    assert!(report.ok(), "{:?}", report.lines());
    h.keys("<f5>");
    h.keys("<f6>");
    let mut times = Vec::with_capacity(KEYS);
    for _ in 0..KEYS {
        let before = length(&h);
        let started = Instant::now();
        h.keys("<f6>");
        times.push(started.elapsed().as_secs_f64() * 1e3);
        assert_eq!(length(&h), before + CURSORS, "every body inserted");
    }
    let per_key = median(times);
    println!("a Lua each body at {CURSORS} cursors on 50 MB: {per_key:.3} ms per key (median of {KEYS})");
    bench_report("B36", "lua_each_1000_cursors", per_key, "ms");
}
