// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs and reads the files they write, never on the core"
)]

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_app::headless::{Harness, ext};
use ned_base::BufferId;
use ned_core::command::kbd_macro;
use ned_core::value::Value;
use ned_display::TermState;
use ned_term::manager::{self, Placement, TermKind, TermSpec};

use common::{engine, harness, name_of};

const LIMIT: Duration = Duration::from_secs(10);

fn recorder(h: &mut Harness, file: &Path, extra: &str) -> BufferId {
    let script = format!("stty raw -echo && printf ready && {extra} exec cat > \"$1\"");
    let mut argv = ned_platform::test_tools::posix_argv(&["/bin/sh", "-c", &script, "recorder"]);
    argv.push(file.as_os_str().to_owned());
    let spec = TermSpec {
        name: Arc::from("recorder"),
        kind: TermKind::Command,
        argv,
        cwd: h.fixture().dir().to_path_buf(),
        env: common::posix_env(),
        placement: Placement::Window,
        state: TermState::Char,
        follow: false,
    };
    let b = h.update(|cx| manager::spawn(cx, spec)).expect("a recorder");
    let name = name_of(h, b);
    let args = vec![
        Value::Str(Arc::from(name)),
        Value::Str(Arc::from("ready")),
        Value::Int(10_000),
    ];
    assert_eq!(
        ext::term::call(h, "wait_screen", args).expect("a wait"),
        Value::Bool(true)
    );
    b
}

fn recording(h: &mut Harness, file: &Path, expected: &str) -> String {
    let deadline = Instant::now() + LIMIT;
    loop {
        h.settle();
        let now = String::from_utf8_lossy(&std::fs::read(file).unwrap_or_default()).into_owned();
        if now == expected || Instant::now() > deadline {
            return now;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn hold_route(h: &mut Harness) {
    ext::term::call(h, "hold_route", Vec::new()).expect("a held route");
}

/// `stale` uses the snapshot saved by [`hold_route`].
fn type_keys(h: &mut Harness, keys: &str, stale: bool) -> (i64, i64) {
    let mut opts = std::collections::BTreeMap::new();
    opts.insert(Arc::from("stale"), Value::Bool(stale));
    let args = vec![Value::Str(Arc::from(keys)), Value::Map(std::rc::Rc::new(opts))];
    let Value::Map(counts) = ext::term::call(h, "type", args).expect("typing") else {
        panic!("counts");
    };
    let count = |k: &str| counts.get(k).and_then(Value::as_int).expect("a count");
    (count("bypassed"), count("routed"))
}

#[test]
fn recording_a_macro_stops_the_bypass_and_its_replay_comes_before_later_keys() {
    let mut h = harness();
    if !engine(&mut h) {
        return;
    }
    let file = h.fixture().dir().join("keys");
    recorder(&mut h, &file, "");
    assert!(
        h.snapshot()
            .term_route
            .as_ref()
            .is_some_and(|r| !r.recording_macro)
    );
    h.update(|cx| kbd_macro::start(cx.editor(), false, None))
        .expect("recording");
    let route = h.snapshot().term_route.clone().expect("a route while recording");
    assert!(
        route.recording_macro,
        "recording routes every key through the core"
    );
    assert_eq!(type_keys(&mut h, "x y", false), (0, 2));
    h.update(|cx| kbd_macro::end(cx, None)).expect("a macro");
    hold_route(&mut h);
    let queued = h.update(|cx| {
        kbd_macro::call(cx, Some(1), false, None).expect("a replay");
        let ed = cx.editor();
        let router = ed.reg.hooks.term_router.clone().expect("the terminal router");
        router.route(ed, ed.route().load()).map(|r| r.replay_pending)
    });
    assert_eq!(queued, Some(true), "a queued replay stops the bypass");
    assert_eq!(
        type_keys(&mut h, "a b", true),
        (0, 2),
        "a route shown before the replay was queued never bypasses it"
    );
    assert_eq!(
        type_keys(&mut h, "c", false),
        (1, 0),
        "the replay is over: the keys bypass again"
    );
    assert_eq!(recording(&mut h, &file, "xyxyabc"), "xyxyabc");
}

#[test]
fn a_prompt_opened_while_typing_takes_the_keys_typed_after_it() {
    let mut h = harness();
    if !engine(&mut h) {
        return;
    }
    let file = h.fixture().dir().join("keys");
    let b = recorder(&mut h, &file, "");
    let before = h.snapshot().term_route.clone().expect("a route");
    hold_route(&mut h);
    assert_eq!(type_keys(&mut h, "a b", false), (2, 0));
    // An OSC 52 clipboard request can open a prompt between keystrokes.
    h.update(|cx| {
        cx.spawn(ned_core::runtime::TaskScope::Detached, "ask", move |core| {
            Box::pin(async move {
                let asker = ned_core::prompt::Asker::for_task(&core, ned_base::CancelToken::detached())
                    .expect("outside update")
                    .expect("a frame");
                let spec = ned_core::command::args::ArgSpec::Text {
                    prompt: Arc::from("Answer: "),
                    history: None,
                    initial: ned_core::command::args::Initial::Empty,
                };
                let _answered = ned_core::prompt::ask(&core, asker, &spec, None).await;
            })
        });
    });
    assert!(
        before.epoch != h.core().services().route.load(),
        "the prompt moved the route epoch"
    );
    let (bypassed, routed) = type_keys(&mut h, "x y z", true);
    assert_eq!(
        (bypassed, routed),
        (0, 3),
        "every key typed on the route from before the prompt went to the core"
    );
    h.update(|cx| manager::send(cx, b, manager::TermInput::Text("!".into())))
        .expect("end marker");
    assert_eq!(
        recording(&mut h, &file, "ab!"),
        "ab!",
        "the program got none of them"
    );
    let shown = h.update(|cx| {
        let ed = cx.editor();
        let prompt = first_prompt(ed);
        ned_core::prompt::buffer::input(ed, prompt)
    });
    assert_eq!(shown.as_deref(), Some("xyz"), "the prompt got them");
}

#[test]
fn no_key_bypasses_the_core_while_startup_context_holds_typing() {
    let mut h = harness();
    if !engine(&mut h) {
        return;
    }
    let file = h.fixture().dir().join("keys");
    let b = recorder(&mut h, &file, "");
    assert_eq!(
        type_keys(&mut h, "a C-g", false),
        (2, 0),
        "a plain terminal bypasses"
    );
    hold_route(&mut h);
    let held = h
        .update(|cx| manager::Writes::hold_typing(cx.editor(), b))
        .expect("hold");
    assert_eq!(
        type_keys(&mut h, "b C-g ESC", true),
        (0, 3),
        "the route shown before the hold is stale"
    );
    assert_eq!(
        type_keys(&mut h, "c C-g ESC", false),
        (0, 3),
        "and none is published while it lasts"
    );
    h.update(|cx| held.answering(cx.editor(), true));
    assert_eq!(
        type_keys(&mut h, "d C-g", false),
        (0, 2),
        "the answers to a question go through the core too"
    );
    h.update(|cx| held.end(cx.editor()));
    assert_eq!(type_keys(&mut h, "e", false), (1, 0), "the route is back");
    let expected = "a\u{7}\u{1b}\u{1b}d\u{7}b\u{7}c\u{7}e";
    assert_eq!(recording(&mut h, &file, expected), expected);
}

#[test]
fn keys_for_a_loading_menu_never_reach_the_program() {
    use ned_core::command::Handler;
    use ned_core::runtime::PendingMenuInput;

    let mut h = harness();
    if !engine(&mut h) {
        return;
    }
    let file = h.fixture().dir().join("keys");
    recorder(&mut h, &file, "");
    h.update(|cx| {
        let commands = &mut cx.editor().reg.commands;
        let id = commands.id("grep.project").expect("the command");
        commands.get_mut(id).expect("command").handler = Handler::Async(|core, inv, _| {
            Box::pin(async move {
                let _input = core.update(|cx| PendingMenuInput::begin(cx, &inv))?;
                inv.cancel.cancelled().await;
                Ok(())
            })
        });
    });
    hold_route(&mut h);
    h.run("menu", |core| async move { grep(&core) });
    h.settle();
    assert_eq!(type_keys(&mut h, "x", true), (0, 1));
    assert_eq!(type_keys(&mut h, "y", false), (0, 1));
    h.keys("C-g");
    assert!(h.snapshot().term_route.is_some());
    type_keys(&mut h, "a b", false);
    assert_eq!(recording(&mut h, &file, "ab"), "ab");
}

#[test]
fn a_query_typed_while_a_picker_finds_its_project_never_reaches_the_program() {
    use ned_core::command::{Handler, look_up};
    let mut h = harness();
    if !engine(&mut h) {
        return;
    }
    let file = h.fixture().dir().join("keys");
    recorder(&mut h, &file, "");
    h.update(|cx| {
        let commands = &mut cx.editor().reg.commands;
        let id = commands.id("grep.project").expect("the picker's command");
        commands.get_mut(id).expect("command").handler = Handler::Async(|core, inv, _| {
            Box::pin(async move {
                look_up(&core, &inv, std::future::pending::<Result<(), _>>())
                    .await
                    .map(drop)
            })
        });
    });
    for stale in [true, false] {
        assert_eq!(type_keys(&mut h, "a", false), (1, 0));
        if stale {
            hold_route(&mut h);
        }
        h.run("grep", |core| async move { grep(&core) });
        h.settle();
        assert_eq!(type_keys(&mut h, "x", stale), (0, 1), "stale: {stale}");
        assert_eq!(type_keys(&mut h, "y z", false), (0, 2), "stale: {stale}");
        // The first key after quitting still waits behind the discarded keys.
        h.keys("C-g");
        assert_eq!(
            type_keys(&mut h, "b c", false),
            (1, 1),
            "the keys bypass the core again"
        );
    }
    assert_eq!(recording(&mut h, &file, "abcabc"), "abcabc");
}

fn grep(core: &ned_core::AsyncCx) {
    let call = core
        .read(|r| {
            let ed = r.editor();
            let frame = ed.focused_frame()?;
            Some(ned_core::command::dispatch::ResolvedCall {
                command: ed.reg.commands.id("grep.project")?,
                keys: ned_display::KeySeq::Keys(Default::default()),
                origin: ned_core::command::InvokeOrigin::Key,
                input: ned_display::InputOrigin::Interactive,
                args: None,
                prefix: None,
                shift_translated: false,
                frame,
                view: ed.focused_view(frame)?,
                press: None,
            })
        })
        .expect("free")
        .expect("the terminal's window");
    ned_core::command::dispatch::dispatch(core, call);
}

fn first_prompt(ed: &ned_core::Editor) -> ned_base::PromptId {
    let frame = ed.focused_frame().expect("a frame");
    ned_core::prompt::buffer::innermost(ed, frame).expect("a prompt")
}
