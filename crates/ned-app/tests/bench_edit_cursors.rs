// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! B9's 3 ms budget includes dispatch, commit and post-invocation hooks.
//! These commands need the app harness to load all command libraries.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_app::headless::Harness;
use ned_base::{BufferId, ViewId};
use ned_core::command::dispatch::{ResolvedCall, dispatch};
use ned_core::command::{ArgValue, Args, InvokeOrigin};
use ned_core::edit::commit::commit_buffer;
use ned_display::{InputOrigin, KeySeq};
use ned_text::{Selection, SelectionSet};

const SIZE: usize = 50 * 1024 * 1024;

const CURSORS: usize = 1_000;

const RUNS: usize = 21;

fn filled() -> (Harness, BufferId, ViewId, usize) {
    let mut h = common::harness();
    let line = "    for (int i = 0; i < count; i++) { total += values[i] * weights[i]; }\n";
    let text = line.repeat(SIZE / line.len());
    let (b, view) = h.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("a frame");
        let view = ed.focused_view(frame).expect("a window");
        let b = ed.views[view].buffer;
        cx.edit(b).expect("writable").insert(0, &text).expect("empty");
        commit_buffer(cx, b);
        // Leave enough words ahead of each caret for the repeated motions and kills.
        let step = text.len() / CURSORS;
        let at = |i: usize| i * step + line.len() / 2;
        let sels = &mut cx.editor().views[view].sels;
        *sels = SelectionSet::new(at(0));
        sels.extend((1..CURSORS).map(|i| Selection::at(at(i))));
        (b, view)
    });
    (h, b, view, text.len())
}

fn key(h: &mut Harness, view: ViewId, name: &str, text: Option<&str>) -> Duration {
    let (name, text) = (name.to_owned(), text.map(Arc::<str>::from));
    h.run("bench", move |core| async move {
        let call = core
            .read(|r| {
                let ed = r.editor();
                Some(ResolvedCall {
                    command: ed.reg.commands.id(&name)?,
                    keys: KeySeq::Keys(Default::default()),
                    origin: InvokeOrigin::Key,
                    input: InputOrigin::Interactive,
                    args: text.map(|t| Args(std::iter::once(ArgValue::Text(t)).collect())),
                    prefix: None,
                    shift_translated: false,
                    frame: ed.focused_frame()?,
                    view,
                    press: None,
                })
            })
            .expect("free")
            .expect("the command is defined");
        let started = Instant::now();
        dispatch(&core, call);
        started.elapsed()
    })
    .expect("the key ran")
}

fn median_ms(mut runs: Vec<Duration>) -> f64 {
    runs.sort();
    runs[runs.len() / 2].as_secs_f64() * 1e3
}

fn cursors(h: &mut Harness, view: ViewId) -> usize {
    h.update(|cx| cx.editor().views[view].sels.len())
}

#[test]
#[ignore = "bench: cargo xtask bench --report B9"]
fn b9_edit_typing_1000_per_key() {
    let (mut h, b, view, filled_len) = filled();
    let (mut typing, mut deleting) = (Vec::new(), Vec::new());
    for _ in 0..RUNS {
        typing.push(key(&mut h, view, "edit.self_insert", Some("x")));
        deleting.push(key(&mut h, view, "edit.delete_backward_char", None));
    }
    assert_eq!(cursors(&mut h, view), CURSORS);
    let len = h.update(|cx| cx.editor().buffers.get(b).map(|b| b.text().len()));
    assert_eq!(len, Some(filled_len), "every x typed was deleted");
    ned_base::budget::bench_report("B9", "edit_self_insert_1000_per_key", median_ms(typing), "ms");
    ned_base::budget::bench_report(
        "B9",
        "edit_delete_backward_1000_per_key",
        median_ms(deleting),
        "ms",
    );
}

#[test]
#[ignore = "bench: cargo xtask bench --report B9"]
fn b9_move_word_1000_per_key() {
    let (mut h, _, view, _) = filled();
    let runs: Vec<Duration> = (0..RUNS)
        .map(|_| key(&mut h, view, "move.word_forward", None))
        .collect();
    assert_eq!(cursors(&mut h, view), CURSORS);
    ned_base::budget::bench_report("B9", "move_word_forward_1000_per_key", median_ms(runs), "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B9"]
fn b9_kill_word_1000_per_key() {
    let (mut h, _, view, _) = filled();
    let runs: Vec<Duration> = (0..RUNS)
        .map(|_| key(&mut h, view, "edit.kill_word", None))
        .collect();
    assert_eq!(cursors(&mut h, view), CURSORS);
    ned_base::budget::bench_report("B9", "edit_kill_word_1000_per_key", median_ms(runs), "ms");
}
