// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod common;

use std::hint::black_box;
use std::time::{Duration, Instant};

use common::TestCore;
use ned_base::budget::bench_report;
use ned_base::{BufferId, CancelToken, Prio, ViewId};
use ned_core::buffer::BufferSpec;
use ned_core::compare::base::Base;
use ned_core::compare::model::{Model, Side, hunks};
use ned_core::compare::{self, Layout, Request, session};
use ned_core::event::{EventKind, bus};
use ned_core::view::view::with_layout;
use ned_core::{Handle, Value};
use ned_layout::Top;
use ned_text::Text;
use tokio::task::LocalSet;

const SCREEN_ROWS: u32 = 60;

enum Edits {
    Mixed,
    LargeDeletion,
}

fn texts(edits: Edits) -> (Text, Text) {
    let (mut old, mut new) = (String::new(), String::new());
    for n in 0..200_000 {
        let line = format!("    let value_{n} = compute({n}, \"line {n}\");\n");
        old.push_str(&line);
        match edits {
            Edits::LargeDeletion if (50_000..150_000).contains(&n) => {}
            Edits::Mixed if n % 3000 == 500 => {}
            Edits::Mixed if n % 3000 == 1500 => {
                new.push_str(&line);
                new.push_str("    added();\n    and_more();\n");
            }
            _ if n % 1000 == 500 => new.push_str(&format!("    let value_{n} = changed({n});\n")),
            _ => new.push_str(&line),
        }
    }
    (Text::from(old.as_str()), Text::from(new.as_str()))
}

async fn timed_model(t: &TestCore, a: &Text, b: &Text) -> (Duration, Model) {
    let (a, b) = (a.clone(), b.clone());
    let job = t
        .core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |cancel| {
            let start = Instant::now();
            let found = hunks(&a, &b, cancel).expect("the line diff");
            let model = Model::new(found, a.line_count(), b.line_count())
                .refine(&a, &b, cancel)
                .expect("the changed words");
            (start.elapsed(), model)
        });
    job.await.expect("the CPU job completes")
}

#[test]
#[ignore = "bench: cargo xtask bench --report B54"]
fn b54_compare_diff_200k() {
    let t = TestCore::new();
    let local = LocalSet::new();
    let (a, b) = texts(Edits::Mixed);
    let best = (0..5)
        .map(|_| {
            let (elapsed, model) = local.block_on(&t.rt, timed_model(&t, &a, &b));
            assert_eq!(model.hunks().len(), 200);
            assert!(
                model.words(2).is_some(),
                "the first replacement has changed words"
            );
            black_box(model);
            elapsed
        })
        .min()
        .expect("five samples");
    bench_report("B54", "diff_200k", best.as_secs_f64() * 1e3, "ms");
}

async fn open(t: &TestCore, view: ViewId, a: BufferId, b: BufferId, layout: Layout) -> u64 {
    let id = t
        .core
        .update(|cx| {
            cx.editor().show_buffer(view, b);
            cx.editor().views[view].layout.set_top(Top::at(0));
            let id = compare::start(
                cx,
                Request {
                    a,
                    b,
                    base: Base::Buffer(a),
                    owns_a: false,
                    owns_b: false,
                    view,
                    owns_view: false,
                    layout,
                    auto: false,
                },
            )
            .expect("the comparison starts");
            let ed = cx.editor();
            let c = session::get(ed, id).expect("the comparison");
            assert_eq!(c.layout, layout);
            let cols = if layout == Layout::SideBySide { 40 } else { 80 };
            for v in [Some(view), c.a_view].into_iter().flatten() {
                let window = &mut ed.views[v].layout;
                let mut params = window.params().clone();
                params.text_cols = cols;
                window.set_params(params);
                window.set_rows(SCREEN_ROWS);
            }
            id
        })
        .expect("free");

    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let ready = t
                .core
                .read(|r| {
                    session::get(r.editor(), id)
                        .expect("the comparison")
                        .fresh_model(r.editor())
                        .is_some()
                })
                .expect("free");
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the diff lands before scrolling");

    id
}

/// The mean and worst core time per scroll step, including delivery of the visible-range hook.
async fn scroll_cost(
    t: &TestCore,
    a: BufferId,
    b: BufferId,
    layout: Layout,
    tops: &[u32],
) -> (Duration, Duration) {
    let view = t.window();
    let id = open(t, view, a, b, layout).await;
    let (mut total, mut worst) = (Duration::ZERO, Duration::ZERO);
    for &top in tops {
        let start = Instant::now();
        let version = t
            .core
            .update(|cx| {
                with_layout(cx.editor(), view, |layout, doc| {
                    layout.set_top(Top::at(top));
                    doc.version()
                })
                .expect("the window")
            })
            .expect("free");
        bus::run_all(
            &t.core,
            EventKind::ViewVisibleRange,
            Some(b),
            vec![
                Value::Handle(Handle::View(view)),
                Value::Int(i64::from(top)),
                Value::Int(i64::from(top + SCREEN_ROWS - 1)),
                Value::Int(version.0 as i64),
            ],
        )
        .await
        .expect("the visible-range hook runs");
        let elapsed = start.elapsed();
        total += elapsed;
        worst = worst.max(elapsed);
    }
    // The deletion is still in the last screen's margin.
    t.core
        .update(|cx| {
            with_layout(cx.editor(), view, |window, doc| match layout {
                Layout::SideBySide => assert_eq!(window.block_info(doc, 49_999).below, 2_000),
                Layout::Inline => assert_eq!(window.block_info(doc, 50_000).above, 401),
            })
            .expect("the window");
            if layout == Layout::SideBySide {
                let ed = cx.editor();
                let c = session::get(ed, id).expect("the comparison");
                let other = c.a_view.expect("the other window");
                let top = ed.views[view].layout.top().block;
                let facing = c.fresh_model(ed).expect("the scroll model").facing(Side::B, top);
                assert_eq!(ed.views[other].layout.top().block, facing, "A follows B");
            }
            compare::end(cx, id, None);
        })
        .expect("free");
    (total / tops.len() as u32, worst)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B55"]
fn b55_compare_screen_200k() {
    let t = TestCore::new();
    let local = LocalSet::new();
    let (a, b) = texts(Edits::Mixed);
    let (_, model) = local.block_on(&t.rt, timed_model(&t, &a, &b));
    assert_eq!(model.hunks().len(), 200);

    let start = Instant::now();
    for k in 0..1_000u32 {
        let top = k * 199;
        let shown = model.hunks_in(Side::B, top.saturating_sub(SCREEN_ROWS)..top + 2 * SCREEN_ROWS);
        let anchor = model.anchor(Side::B, top).unwrap_or(0);
        black_box((shown, model.facing(Side::B, anchor)));
    }
    bench_report(
        "B55",
        "screen_200k",
        start.elapsed().as_secs_f64() * 1e6 / 1_000.0,
        "us",
    );

    let (old, new) = texts(Edits::LargeDeletion);
    let (a, b) = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            (
                ed.create_buffer(BufferSpec::scratch("old").with_text(old)),
                ed.create_buffer(BufferSpec::scratch("new").with_text(new)),
            )
        })
        .expect("free");
    let mut tops: Vec<u32> = (0..100_000).step_by(997).collect();
    tops.extend(49_950..50_010);
    local.block_on(&t.rt, async {
        let side = scroll_cost(&t, a, b, Layout::SideBySide, &tops).await;
        let inline = scroll_cost(&t, a, b, Layout::Inline, &tops).await;
        bench_report(
            "B55",
            "scroll_200k",
            side.0.max(inline.0).as_secs_f64() * 1e6,
            "us",
        );
        bench_report("B55", "huge_hunk", side.1.max(inline.1).as_secs_f64() * 1e6, "us");
    });
}
