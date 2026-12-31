// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs and reads the files they write, never on the core"
)]

mod common;

use std::cell::Cell;
use std::ffi::OsString;
use std::rc::Rc;
use std::sync::Arc;

use ned_app::headless::{Harness, ext};
use ned_base::BufferId;
use ned_core::option::OptScope;
use ned_core::option::provenance::Source;
use ned_core::option::store::{self, SetRequest};
use ned_core::value::Value;
use ned_display::TermState;
use ned_term::manager;
use ned_term::record::TermEvent;

use common::{LIMIT, engine, harness, name_of, state, wait_screen};

fn set_option(h: &mut Harness, name: &str, value: Value) {
    h.update(|cx| {
        let option = cx.editor().reg.options.id(name).expect("the option");
        let request = SetRequest {
            option,
            scope: OptScope::Global,
            value: Some(value),
            source: Source::Session,
        };
        store::set_now(cx, request)
    })
    .expect("the option takes the value");
}

fn passthrough_programs(h: &mut Harness, programs: &[&str]) {
    let programs = programs.iter().copied().map(Value::from).collect();
    set_option(h, "terminal.passthrough_programs", Value::List(programs));
}

fn program_keys(h: &mut Harness, entry: &str) {
    set_option(
        h,
        "terminal.program_keys",
        Value::List([Value::from(entry)].into_iter().collect()),
    );
}

#[track_caller]
fn wait_state(h: &mut Harness, b: BufferId, wanted: TermState) {
    let is = |h: &Harness| {
        h.core()
            .read(|r| manager::state(r.editor(), b) == Some(wanted))
            .expect("editor")
    };
    if h.wait_for(is, LIMIT).is_err() {
        panic!("{:?}, not {wanted:?}", state(h, b));
    }
}

fn screen(h: &mut Harness, b: BufferId) -> String {
    let name = name_of(h, b);
    match ext::term::call(h, "screen", vec![Value::Str(Arc::from(name))]).expect("a screen") {
        Value::Str(s) => s.to_string(),
        other => panic!("a screen, not {other:?}"),
    }
}

fn output_seen(h: &mut Harness, b: BufferId) -> Rc<Cell<u64>> {
    let seen = Rc::new(Cell::new(0));
    let last = Rc::clone(&seen);
    h.update(|cx| {
        manager::subscribe(
            cx,
            b,
            Rc::new(move |_, _, event| {
                if let TermEvent::Output { content_seq } = event {
                    last.set(*content_seq);
                }
            }),
        )
    })
    .expect("an output listener");
    seen
}

#[test]
fn closing_the_quick_shell_retires_its_frame() {
    use ned_core::server::{quick_frame, quick_toggle};

    let mut h = Harness::new(Default::default()).expect("editor");
    let first = h.update(|cx| {
        quick_toggle(cx).expect("new quick terminal");
        quick_frame(cx.editor()).expect("first frame")
    });
    // The inert job service immediately exits the shell.
    h.wait_for(
        |h| {
            h.core()
                .read(|r| quick_frame(r.editor()).is_none())
                .expect("editor")
        },
        LIMIT,
    )
    .expect("the quick frame closes with its terminal");
    set_option(&mut h, "terminal.kill_buffer_on_exit", Value::Bool(false));
    h.update(quick_toggle).expect("replacement shell");
    let next = h.update(|cx| quick_frame(cx.editor())).expect("new frame");
    assert_ne!(first, next);
    assert_eq!(h.update(|cx| manager::buffers(cx.editor()).len()), 1);
}

#[test]
fn quitting_a_retained_quick_shell_allows_the_next_toggle_to_start_one() {
    use ned_core::server::{quick_frame, quick_toggle};

    let mut h = Harness::new(Default::default()).expect("editor");
    set_option(&mut h, "terminal.kill_buffer_on_exit", Value::Bool(false));
    h.update(quick_toggle).expect("new quick terminal");
    let first = h.update(|cx| manager::buffers(cx.editor())[0]);
    wait_state(&mut h, first, TermState::Exited);
    h.keys("q").settle();
    assert!(h.update(|cx| cx.editor().buffers.get(first).is_none()));
    h.update(quick_toggle).expect("hide");
    h.update(quick_toggle).expect("show");
    h.update(|cx| {
        let ed = cx.editor();
        let frame = quick_frame(ed).expect("quick frame");
        let view = ed.focused_view(frame).expect("window");
        assert_eq!(manager::buffers(ed), &[ed.views[view].buffer]);
    });
}

#[test]
fn the_quick_terminal_reads_its_name_only_when_created() {
    use ned_core::server::{close_frame, quick_frame, quick_toggle};

    let mut h = Harness::new(Default::default()).expect("editor");
    // The harness's inert job service reports an immediate shell exit.
    set_option(&mut h, "terminal.kill_buffer_on_exit", Value::Bool(false));
    set_option(&mut h, "quick_terminal.name", Value::from("quake"));
    h.update(quick_toggle).expect("new quick terminal");
    let first = h.update(|cx| manager::buffers(cx.editor())[0]);
    assert_eq!(name_of(&mut h, first), "quake");

    set_option(&mut h, "quick_terminal.name", Value::from("notes"));
    h.update(quick_toggle).expect("hide");
    h.update(quick_toggle).expect("show");
    assert_eq!(name_of(&mut h, first), "quake");
    h.update(|cx| {
        let frame = quick_frame(cx.editor()).expect("quick frame");
        close_frame(cx, frame).expect("close the quick terminal's frame");
    });
    h.update(quick_toggle).expect("new quick terminal");
    let next = h.update(|cx| *manager::buffers(cx.editor()).last().expect("terminal"));
    assert_eq!(name_of(&mut h, next), "notes");
}

/// A resize after exit must not leave a foreground read pending across restart.
#[test]
fn a_restart_gets_passthrough_after_a_resize_of_the_ended_terminal() {
    let mut h = harness();
    if !engine(&mut h) {
        return;
    }
    passthrough_programs(&mut h, &["sh", "bash", "dash"]);
    program_keys(&mut h, "cat C-d");
    let script = "if [ -e ran ]; then printf '\\033[?1049hready'; read x; else : > ran; echo first; fi";
    let mut spec = common::spec(&h, "pager", script);
    spec.env
        .insert(0, (OsString::from("PS1"), Some(OsString::from("$ "))));
    let b = h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
    h.settle();
    wait_state(&mut h, b, TermState::Exited);
    let shared = h
        .update(|cx| manager::terminal(cx.editor(), b))
        .expect("the terminal");
    let seq = shared.content_seq();
    let seen = output_seen(&mut h, b);
    let frame = h.update(|cx| cx.editor().focused_frame()).expect("a frame");
    h.send(ned_display::UiMsg::Resize {
        frame,
        size_px: (100 * 8, 40 * 20),
        scale: 1.0,
    });
    h.wait_for(|_| seen.get() > seq, LIMIT)
        .expect("the watchers heard the resize");
    h.keys("g");
    assert!(wait_screen(&mut h, b, "ready"), "{}", screen(&mut h, b));
    wait_state(&mut h, b, TermState::Passthrough);
}
