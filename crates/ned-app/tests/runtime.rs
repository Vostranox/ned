// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread prepares files and waits for the editor"
)]

mod common;

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use common::{
    buffer_id, define, eval_lua, harness, harness_with, insert_at_head, last_command, sleep_then_insert,
    tainted,
};
use futures_util::future::LocalBoxFuture;
use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{BatchLimits, BufferId, Merge, Pos, UnitId, ViewId};
use ned_core::command::{
    ArgSpec, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation, Prefix,
};
use ned_core::cx::{AsyncCx, Cx, ReadCx};
use ned_core::decor::{HighlightSink, ViewCtx, ViewportDecorator};
use ned_core::edit::{Caps, Origin};
use ned_core::editor::Editor;
use ned_core::keymap::{Binding, Predicate};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::runtime::{BatchApply, Progress};
use ned_core::value::{Callback, Value};
use ned_text::{Gravity, Selection, SelectionSet, Text};

fn slow_a(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    sleep_then_insert(core, inv, 30, "A")
}

fn sleepy_a(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    sleep_then_insert(core, inv, 1000, "A")
}

fn with_slow(mut h: Harness) -> Harness {
    define(
        &mut h,
        "test.slow_insert",
        Handler::Async(slow_a),
        CmdFlags::empty(),
        "<f5>",
    );
    define(
        &mut h,
        "test.sleepy_insert",
        Handler::Async(sleepy_a),
        CmdFlags::empty(),
        "<f9>",
    );
    h
}

#[test]
fn replaying_holders_never_expire_and_typed_ones_are_backgrounded() {
    let mut h = with_slow(harness());
    h.replay("<f9> b");
    h.advance(Duration::from_millis(500));
    assert_eq!(h.buffer("scratch"), "", "a replaying holder keeps the gate");
    h.advance(Duration::from_millis(500));
    assert_eq!(h.buffer("scratch"), "Ab");

    let mut h = with_slow(harness());
    h.keys("<f9> b");
    h.advance(Duration::from_millis(200));
    assert_eq!(
        h.buffer("scratch"),
        "b",
        "after input.gate_ms the holder is backgrounded"
    );
    // The background command's detached token survives quit.
    h.interrupt();
    h.advance(Duration::from_millis(800));
    assert_eq!(h.buffer("scratch"), "bA");
}

#[test]
fn a_lookup_can_still_be_interrupted_after_the_gate_opens() {
    let mut h = harness();
    define(
        &mut h,
        "test.lookup",
        Handler::Async(|core, inv, args| {
            Box::pin(async move {
                let _interrupt = core.keep_interruptible(&inv.cancel);
                sleepy_a(core, inv, args).await
            })
        }),
        CmdFlags::empty(),
        "<f9>",
    );
    h.keys("<f9> b");
    h.advance(Duration::from_millis(200));
    assert_eq!(h.buffer("scratch"), "b");
    h.keys("C-g");
    h.advance(Duration::from_millis(800));
    assert_eq!(h.buffer("scratch"), "b");
}

fn boom(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    insert_at_head(cx, inv.view, "doomed")?;
    panic!("boom in a command");
}

fn async_boom(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let due = core.services().clock.now() + Duration::from_millis(5);
        core.sleep_until(due).await;
        core.update(|cx| insert_at_head(cx, inv.view, "doomed"))??;
        panic!("boom after an await");
    })
}

#[test]
fn a_panic_in_a_command_rolls_back_its_edits() {
    let mut h = harness();
    define(
        &mut h,
        "test.boom",
        Handler::Sync(boom),
        CmdFlags::empty(),
        "<f6>",
    );
    define(
        &mut h,
        "test.async_boom",
        Handler::Async(async_boom),
        CmdFlags::empty(),
        "<f7>",
    );
    h.type_text("kept");
    h.keys("<f6>");
    assert_eq!(h.buffer("scratch"), "kept");
    assert!(tainted(&h));
    let echo = h.echo().unwrap_or_default();
    assert!(echo.contains("internal error: boom in a command"), "{echo}");
    h.keys("<f7>");
    h.advance(Duration::from_millis(5));
    assert_eq!(h.buffer("scratch"), "kept");
    assert!(h.echo().unwrap_or_default().contains("boom after an await"));
    h.type_text("!");
    assert_eq!(h.buffer("scratch"), "kept!", "the editor keeps working");
}

#[test]
fn a_panic_in_an_apply_rolls_back_its_edits() {
    let mut h = harness();
    h.type_text("kept");
    let scratch = buffer_id(&h, "scratch");
    h.core().services().core.apply("test-service", move |cx| {
        if let Ok(mut tx) = cx.edit(scratch) {
            let _ = tx.insert(0, "doomed");
        }
        panic!("boom in an apply");
    });
    h.settle();
    assert_eq!(h.buffer("scratch"), "kept");
    assert!(tainted(&h));
    assert!(h.echo().unwrap_or_default().contains("boom in an apply"));
}

#[test]
fn a_read_in_the_middle_of_a_transaction_equals_the_read_after_its_commit() {
    let mut h = harness();
    h.type_text("0123456789");
    let scratch = buffer_id(&h, "scratch");
    let (anchor, mid) = h.update(move |cx| {
        let ed = cx.editor();
        ed.flush(scratch);
        let anchor = ed
            .buffers
            .get_mut(scratch)
            .map(|b| b.derived().anchors.create(5, Gravity::Left));
        let anchor = anchor.expect("the buffer exists");
        let mut tx = cx.edit(scratch).expect("scratch is writable");
        tx.insert(0, "ab").expect("inside the text");
        tx.delete(7..9).expect("inside the text");
        tx.insert(3, "xyz").expect("inside the text");
        // The pending edits must reach the anchors before the read.
        let ed = cx.editor();
        ed.flush(scratch);
        let mid = ed
            .buffers
            .get_mut(scratch)
            .and_then(|b| b.derived().anchors.pos(anchor));
        (anchor, mid)
    });
    let after = h
        .core()
        .read(|r| r.editor().buffers.get(scratch).map(|b| b.text().len()))
        .expect("the editor is free");
    let post = h.update(move |cx| {
        let ed = cx.editor();
        ed.buffers
            .get_mut(scratch)
            .and_then(|b| b.derived().anchors.pos(anchor))
    });
    assert_eq!(after, Some(13));
    assert_eq!(mid, post);
    assert_eq!(post, Some(10), "5 + 2 inserted before + 3 inserted before");
}

fn append(cx: &mut Cx<'_>, b: BufferId, text: &str) -> CmdResult {
    let mut tx = cx.edit(b).map_err(|e| CmdError::user(e.to_string()))?;
    let end = tx.text().map_or(0, Text::len);
    tx.insert(end, text).map_err(|e| CmdError::user(e.to_string()))
}

#[test]
fn a_spawn_call_whose_caller_left_never_starts() {
    let mut h = harness();
    let scratch = buffer_id(&h, "scratch");
    let sender = h.core().services().core.clone();
    let started = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&started);
    drop(sender.spawn_call(
        Origin::User,
        move |_core: AsyncCx| -> LocalBoxFuture<'static, ()> {
            flag.store(true, Ordering::SeqCst);
            Box::pin(async {})
        },
    ));
    h.settle();
    assert!(!started.load(Ordering::SeqCst));
    assert!(h.core().live_tasks().is_empty());

    let call = sender.spawn_call(
        Origin::User,
        move |core: AsyncCx| -> LocalBoxFuture<'static, bool> {
            Box::pin(async move {
                let due = core.services().clock.now() + Duration::from_millis(10);
                core.sleep_until(due).await;
                matches!(core.update(|cx| append(cx, scratch, "spawned")), Ok(Ok(())))
            })
        },
    );
    let answer = h.services_runtime().spawn(call);
    h.wait_for(|h| !h.core().live_tasks().is_empty(), Duration::from_secs(10))
        .expect("the task starts");
    h.advance(Duration::from_millis(10));
    assert_eq!(h.buffer("scratch"), "spawned");
    let answer = h.services_runtime().block_on(answer).expect("the caller ends");
    assert_eq!(answer, Ok(true));
}

#[derive(Debug, Default)]
struct Pieces(Vec<String>);

impl Merge for Pieces {
    fn merge(&mut self, later: Self) {
        self.0.extend(later.0);
    }

    fn weight(&self) -> usize {
        self.0.len()
    }
}

static APPLIER_CALLS: AtomicUsize = AtomicUsize::new(0);

fn append_two(cx: &mut Cx<'_>, batch: &mut Pieces) -> Progress {
    APPLIER_CALLS.fetch_add(1, Ordering::SeqCst);
    let n = batch.0.len().min(2);
    let text: String = batch.0.drain(..n).collect();
    if let Some(b) = cx.editor().buffers.by_name("scratch") {
        let _ = append(cx, b, &text);
    }
    if batch.0.is_empty() {
        Progress::Done
    } else {
        Progress::More
    }
}

#[test]
fn a_resumable_applier_continues_its_batch_until_done() {
    let mut h = harness();
    let sink = h.update(|cx| {
        let sender = cx.services().core.clone();
        let (sink, consumer) = BatchApply::new(&sender, "test-stream", BatchLimits::ITEMS, append_two);
        cx.attach_stream(consumer);
        sink
    });
    let pieces = ["a", "b", "c", "d", "e"].map(String::from).into();
    sink.try_push(Pieces(pieces)).expect("the stream has room");
    h.settle();
    assert_eq!(h.buffer("scratch"), "abcde");
    assert_eq!(
        APPLIER_CALLS.load(Ordering::SeqCst),
        3,
        "two pieces per call: the batch took three calls"
    );
    sink.try_push(Pieces(vec!["f".to_owned()]))
        .expect("the credit came back");
    drop(sink);
    h.settle();
    assert_eq!(h.buffer("scratch"), "abcdef");
    assert_eq!(APPLIER_CALLS.load(Ordering::SeqCst), 4);
}

fn panicking_applier(_cx: &mut Cx<'_>, _batch: &mut Pieces) -> Progress {
    panic!("boom in an applier");
}

#[test]
fn a_panic_in_an_applier_closes_its_stream() {
    let mut h = harness();
    let sink = h.update(|cx| {
        let sender = cx.services().core.clone();
        let (sink, consumer) = BatchApply::new(&sender, "test-stream", BatchLimits::ITEMS, panicking_applier);
        cx.attach_stream(consumer);
        sink
    });
    sink.try_push(Pieces(vec!["x".to_owned()]))
        .expect("the stream has room");
    h.settle();
    assert!(tainted(&h));
    let echo = h.echo().unwrap_or_default();
    assert!(echo.contains("boom in an applier"), "{echo}");
    assert!(sink.is_closed(), "the consumer is gone, so the producer stops");
    h.type_text("ok");
    assert_eq!(h.buffer("scratch"), "ok", "the editor keeps working");
}

fn in_unit(h: &mut Harness, name: &'static str, f: impl FnOnce(&mut Registrar<'_>) + 'static) -> UnitId {
    h.update(move |cx| {
        let ed = cx.editor();
        let unit = ed.units.open(name);
        f(&mut Registrar::new(ed, unit, OwnerClass::User));
        unit
    })
}

fn roll_back(h: &mut Harness, unit: UnitId) {
    h.update(move |cx| {
        for inverse in cx.editor().units.take_inverses(unit) {
            inverse(cx);
        }
    });
}

fn insert_a(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    insert_at_head(cx, inv.view, "a")
}

fn insert_b(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    insert_at_head(cx, inv.view, "b")
}

#[test]
fn a_system_specific_command_keeps_its_name_and_key_everywhere() {
    for windows in [true, false] {
        let mut h = harness();
        in_unit(&mut h, "commands", move |reg| {
            reg.command(
                CommandDef::anywhere("test.windows", "Insert a.", Handler::Sync(insert_a))
                    .only_on("Windows", windows),
            )
            .expect("the command registers");
            reg.command(CommandDef::anywhere(
                "test.windows_extra",
                "Insert b.",
                Handler::Sync(insert_b),
            ))
            .expect("a partial match registers");
        });
        let init = r#"
            ned.keymap.global("<f6>", ned.cmd.test.windows)
            ned.opt.command.show_all = true
            return ned.command.list({ prefix = "test.windows" })[1] == "test.windows"
        "#;
        let listed = eval_lua(&mut h, "init.lua", init.into()).expect("the shared binding loads");
        assert_eq!(listed, Value::Bool(windows));
        h.keys("M-x test.windows").settle();
        let current = r#"return ned.picker.session().current == "test.windows""#;
        let offered = eval_lua(&mut h, "picker", current.into()).expect("the command picker");
        assert_eq!(offered, Value::Bool(windows));
        for (key, text) in [("RET", "a"), ("<f6>", "aa")] {
            h.keys(key).settle();
            if !windows {
                assert_eq!(h.echo().as_deref(), Some("test.windows works on Windows only"));
            }
            assert_eq!(h.buffer("scratch"), if windows { text } else { "" });
        }
    }
}

#[test]
fn rolling_back_units_out_of_order_keeps_the_newer_binding_and_never_revives_an_older_one() {
    let mut h = harness();
    in_unit(&mut h, "commands", |reg| {
        reg.command(CommandDef::anywhere(
            "test.a",
            "Inserts a.",
            Handler::Sync(insert_a),
        ))
        .expect("the command registers");
        reg.command(CommandDef::anywhere(
            "test.b",
            "Inserts b.",
            Handler::Sync(insert_b),
        ))
        .expect("the command registers");
    });
    let first = in_unit(&mut h, "first", |reg| {
        reg.bind("global", "<f6>", Binding::command("test.a"))
            .expect("the key binds");
    });
    let second = in_unit(&mut h, "second", |reg| {
        reg.bind("global", "<f6>", Binding::command("test.b"))
            .expect("the key binds");
    });
    roll_back(&mut h, first);
    h.keys("<f6>");
    assert_eq!(h.buffer("scratch"), "b", "the newer unit's binding stays");
    roll_back(&mut h, second);
    h.keys("<f6>");
    assert_eq!(
        h.echo().as_deref(),
        Some("<f6> is undefined"),
        "the rolled-back unit's binding does not come back"
    );
}

fn edit_around_a_failing_hook(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let view = inv.view;
    insert_at_head(cx, view, "before ")?;
    let hook = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _args: &[Value]| {
        insert_at_head(cx, view, "hook ")?;
        panic!("boom in a hook");
    }));
    let failed = Rc::new(Cell::new(false));
    let seen = Rc::clone(&failed);
    cx.fire(
        &hook,
        Vec::new(),
        Some(Box::new(move |_cx, result| seen.set(result.is_err()))),
    );
    assert!(failed.get(), "the hook's panic is its error");
    insert_at_head(cx, view, "after")
}

#[test]
fn a_panicking_hook_rolls_back_only_its_own_edits() {
    let mut h = harness();
    define(
        &mut h,
        "test.hooked",
        Handler::Sync(edit_around_a_failing_hook),
        CmdFlags::empty(),
        "<f6>",
    );
    h.keys("<f6>");
    assert_eq!(h.buffer("scratch"), "before after");
    assert!(tainted(&h));
}

fn panics(_r: &ReadCx<'_>) -> bool {
    panic!("boom in a key predicate");
}

#[test]
fn a_panic_while_resolving_a_key_is_contained_and_drops_the_key() {
    let mut h = harness();
    in_unit(&mut h, "predicate", |reg| {
        let guarded = Binding::when(Binding::command("edit.newline"), Predicate::Rust(panics));
        reg.bind("global", "C-c p", guarded).expect("the key binds");
    });
    h.keys("C-c p a");
    assert_eq!(h.buffer("scratch"), "a", "the loop goes on with the next key");
    assert!(tainted(&h));
    let log = h.buffer("Messages");
    assert!(log.contains("boom in a key predicate"), "{log}");
}

#[test]
fn an_interrupt_fired_behind_a_queued_macro_stops_it_before_the_first_edit() {
    let mut h = with_slow(harness());
    // The motion succeeds during recording and stops runaway replay at the buffer end.
    h.keys("a C-a <f3> x C-f <f4>");
    assert_eq!(h.buffer("scratch"), "xa");
    h.hold_snapshots(true);
    common::eval_lua(
        &mut h,
        "init.lua",
        r#"ned.opt.keys.interrupt_keys = { "<f7>" }"#.into(),
    )
    .expect("interrupt key");
    h.keys("<f9>");
    let interrupt = Arc::clone(&h.core().services().interrupt);
    assert!(interrupt.gate_held());
    let before = interrupt.quit.get();
    h.keys("C-u 0 <f4> <f7>").hold_snapshots(false).settle();
    assert_eq!(interrupt.quit.get(), before + 1, "only the UI fired");
    assert!(
        interrupt.last_interrupt().is_some(),
        "the UI saw the new key before redisplay"
    );
    assert_eq!(h.buffer("scratch"), "xa", "no part of the unlimited macro ran");
    h.keys("z");
    assert_eq!(h.buffer("scratch"), "xaz", "typing resumes");
}

fn slow(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    sleep_then_insert(core, inv, 1000, "s")
}

fn repeats(h: &Harness) -> Option<String> {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let (id, ..) = ed.cmdloop.outside.last_repeatable.as_ref()?;
            Some(ed.reg.commands.get(*id)?.name.to_string())
        })
        .expect("the editor is free")
}

fn asks_late(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let clock = core.services().clock.clone();
        core.sleep_until(clock.now() + Duration::from_millis(300)).await;
        let name = ArgSpec::Text {
            prompt: "Name: ".into(),
            history: None,
            initial: Default::default(),
        };
        ned_core::prompt::ask(&core, ned_core::prompt::Asker::of(&inv), &name, None).await?;
        core.sleep_until(clock.now() + Duration::from_millis(300)).await;
        Ok(())
    })
}

#[test]
fn an_edit_made_before_the_question_is_still_the_one_to_repeat_after_the_answer() {
    let mut h = harness();
    define(
        &mut h,
        "test.asks",
        Handler::Async(asks_late),
        CmdFlags::empty(),
        "<f9>",
    );
    h.keys("<f9>").advance(Duration::from_millis(250));
    h.type_text("b");
    h.advance(Duration::from_millis(100));
    let answer = |h: &mut Harness| {
        h.update(|cx| {
            let ed = cx.editor();
            let prompt = ned_core::prompt::buffer::innermost(ed, ed.focused_frame()?)?;
            ed.flush(ed.prompts.get(prompt)?.buffer);
            ned_core::prompt::buffer::input(ed, prompt)
        })
    };
    h.keys("C-x z");
    assert_eq!(
        answer(&mut h).as_deref(),
        Some("b"),
        "the window's last edit runs in the empty prompt"
    );
    h.type_text("m");
    h.keys("C-x z");
    assert_eq!(
        answer(&mut h).as_deref(),
        Some("bmm"),
        "the prompt now has its own last edit"
    );
    assert_eq!(h.buffer("scratch"), "b", "repeat stayed in the prompt");
    h.keys("RET").advance(Duration::from_millis(400));
    assert_eq!(repeats(&h).as_deref(), Some("edit.self_insert"));
    assert_eq!(last_command(&h).as_deref(), Some("edit.self_insert"));
    h.keys("C-x z");
    assert_eq!(h.buffer("scratch"), "bb");
}

#[test]
fn exit_names_scratch_even_without_final_confirmation() {
    let mut h = harness();
    eval_lua(&mut h, "exit", "ned.opt.exit.confirm = false".to_owned()).expect("set exit.confirm");
    h.type_text("notes");
    h.keys("M-x server.exit RET").settle();
    assert!(
        h.screen().contains("1 unsaved (scratch); exit anyway?"),
        "{}",
        h.screen()
    );
    h.keys("n").settle();
    assert_eq!(h.buffer("scratch"), "notes");
}

#[test]
fn an_exit_asks_about_what_its_own_script_just_changed() {
    let mut h = harness_with(&[("f", "original")]);
    h.keys("C-x C-f f RET").settle();
    let script = r#"
        ned.opt.exit.confirm = false
        ned.command.define("test.bye", { doc = "Change and exit.", run = function()
          ned.buffer.current():insert("late ")
          ned.command.run("server.exit")
        end })
        ned.keymap.set("global", "<f9>", "test.bye")
    "#;
    eval_lua(&mut h, "bye", script.to_owned()).expect("defined");
    h.keys("<f9>");
    assert!(h.screen().contains("Save"), "{}", h.screen());
    h.update(|cx| assert!(!cx.editor().ending()));
    h.keys("n").settle();
    assert!(
        h.screen().contains("1 unsaved (f); exit anyway?"),
        "{}",
        h.screen()
    );
    h.keys("n").settle();
    h.type_text("x");
    assert_eq!(h.buffer("f"), "late xoriginal");
}

#[test]
fn a_decided_end_refuses_every_edit() {
    let mut h = harness();
    define(
        &mut h,
        "test.slow",
        Handler::Async(slow),
        CmdFlags::empty(),
        "<f9>",
    );
    h.type_text("a");
    let timer = "ned.timer.after(500, function() ned.buffer.get('scratch'):insert('timer') end)";
    eval_lua(&mut h, "timer", timer.to_owned()).expect("scheduled");
    h.keys("<f9>").advance(Duration::from_millis(300));
    let scratch = buffer_id(&h, "scratch");
    let log = buffer_id(&h, "Messages");
    h.update(ned_core::server::decide_end);
    h.advance(Duration::from_secs(1));
    let refused = "The editor is ending. Cannot edit scratch";
    let errors = h.update(|cx| {
        cx.editor()
            .messages
            .lines()
            .filter(|line| line.contains(refused))
            .count()
    });
    assert_eq!(errors, 2, "the command and the timer");
    let err = eval_lua(
        &mut h,
        "edit",
        "ned.buffer.get('scratch'):insert('lua')".to_owned(),
    )
    .expect_err("refused");
    assert!(err.to_string().contains(refused), "{err}");
    h.update(|cx| {
        for origin in [
            Origin::User,
            Origin::Api(Default::default()),
            Origin::Lua(Default::default()),
        ] {
            let err = cx
                .edit_with(scratch, origin, Caps::WRITABLE)
                .map(drop)
                .expect_err("refused");
            assert_eq!(err.to_string(), refused);
        }
        let caps = Caps::WRITABLE | Caps::NO_UNDO;
        let err = cx
            .edit_with(log, Origin::Provider, caps)
            .map(drop)
            .expect_err("even the log is closed");
        assert_eq!(err.to_string(), "The editor is ending. Cannot edit Messages");
        cx.editor().set_phase(ned_display::CorePhase::Running);
        assert!(
            cx.editor().ending(),
            "a startup still running opens nothing again"
        );
    });
    assert_eq!(h.buffer("scratch"), "a");
}

#[test]
fn a_failing_cursor_keeps_the_other_cursors_edits() {
    let mut h = harness();
    h.type_text("abc");
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected(ed);
        let mut sels = SelectionSet::new(3);
        sels.add(Selection::at(0));
        ed.views[view].sels = sels;
    });
    h.keys("DEL");
    assert_eq!(h.buffer("scratch"), "ab");
    assert_eq!(
        h.echo().as_deref(),
        Some("1 of 2 cursors failed: Beginning of buffer")
    );
}

#[test]
fn a_no_undo_commit_is_an_undo_barrier() {
    let mut h = harness_with(&[("log.txt", "abc")]);
    h.keys("C-x C-f log.txt RET M->");
    h.type_text("d");
    let log = buffer_id(&h, "log.txt");
    h.update(move |cx| {
        let mut tx = cx
            .edit_with(log, Origin::Provider, Caps::NO_UNDO)
            .expect("the buffer is writable");
        let end = tx.text().map_or(0, Text::len);
        tx.insert(end, "zz").expect("inside the text");
    });
    h.keys("C-/");
    assert_eq!(h.echo().as_deref(), Some("No further undo information"));
    assert_eq!(h.buffer("log.txt"), "abcdzz");
    assert!(!tainted(&h));
    assert!(h.screen().contains("log.txt ●"), "{}", h.screen());
}

fn selected(ed: &Editor) -> ViewId {
    ed.focused_frame()
        .and_then(|f| ed.focused_view(f))
        .expect("a window")
}

#[test]
fn background_builds_wait_for_the_ui_to_take_the_last_snapshot() {
    let mut h = harness();
    h.type_text("a");
    let scratch = buffer_id(&h, "scratch");
    let push = move |h: &mut Harness, text: &'static str| {
        h.core().services().core.apply("test-stream", move |cx| {
            let _ = append(cx, scratch, text);
        });
        h.settle();
    };
    h.hold_snapshots(true);
    let before = h.publishes();
    push(&mut h, "b");
    assert_eq!(h.publishes(), before + 1, "the UI took the last one");
    push(&mut h, "c");
    push(&mut h, "d");
    assert_eq!(
        h.publishes(),
        before + 1,
        "no build while the UI holds a snapshot"
    );
    h.hold_snapshots(false);
    assert_eq!(
        h.publishes(),
        before + 2,
        "the UI's take asks for the skipped build"
    );
    assert!(h.screen().contains("abcd"), "{}", h.screen());
}

#[derive(Default)]
struct PanicOnce {
    panicked: bool,
}

impl ViewportDecorator for PanicOnce {
    fn decorate(&mut self, _v: &ViewCtx<'_>, _r: Range<Pos>, _out: &mut HighlightSink) {
        if !self.panicked {
            self.panicked = true;
            panic!("boom in a decorator");
        }
    }
}

#[test]
fn a_panic_in_redisplay_is_contained_and_the_next_batch_draws() {
    let mut h = harness();
    in_unit(&mut h, "decorator", |reg| {
        reg.decorator("test", Box::<PanicOnce>::default());
    });
    assert!(tainted(&h));
    // The failed batch published nothing, so the next batch must redraw every view.
    h.type_text("ok");
    assert!(h.screen().contains("ok"), "{}", h.screen());
    assert!(h.buffer("Messages").contains("boom in a decorator"));
}

thread_local! {
    static READ_MID: Cell<Option<(usize, bool)>> = const { Cell::new(None) };
}

fn other_head_and_face(r: &ReadCx<'_>, b: BufferId, other: ned_base::ViewId) -> Option<(usize, bool)> {
    let ed = r.editor();
    let head = ed.views.get(other)?.sels.primary().head;
    let face = ed.buffers.get(b)?.spans().at(3).and_then(|p| p.face).is_some();
    Some((head, face))
}

thread_local! {
    static OTHER_VIEW: Cell<Option<ned_base::ViewId>> = const { Cell::new(None) };
}

/// One poll, one segment: the insertion is still pending when the read runs.
fn insert_then_read(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| cx.edit(inv.buffer).and_then(|mut tx| tx.insert(0, "XX")))?
            .map_err(|e| CmdError::user(e.to_string()))?;
        let other = OTHER_VIEW
            .with(Cell::get)
            .ok_or_else(|| CmdError::user("no view"))?;
        let seen = core.read(|r| other_head_and_face(r, inv.buffer, other))?;
        READ_MID.with(|s| s.set(seen));
        Ok(())
    })
}

#[test]
fn a_read_through_the_door_flushes_the_pending_edits_first() {
    let mut h = harness();
    h.type_text("hello");
    let scratch = buffer_id(&h, "scratch");
    let other = h.update(move |cx| {
        let face = cx.editor().reg.faces.id("region");
        let patch = ned_text::SpanPatch {
            keys: ned_text::SpanKeys::FACE,
            props: ned_text::SpanProps {
                face,
                ..ned_text::SpanProps::default()
            },
        };
        cx.edit(scratch)
            .and_then(|mut tx| tx.set_span(1..2, patch))
            .expect("inside the text");
        cx.editor()
            .create_view(scratch, ned_core::view::view::ViewRole::Window, 3)
    });
    OTHER_VIEW.with(|v| v.set(Some(other)));
    define(
        &mut h,
        "test.read_mid",
        Handler::Async(insert_then_read),
        CmdFlags::empty(),
        "<f6>",
    );
    h.keys("<f6>");
    let after = h
        .core()
        .read(|r| other_head_and_face(r, scratch, other))
        .expect("the editor is free");
    assert_eq!(
        after,
        Some((5, true)),
        "the head and the span moved with the insertion"
    );
    assert_eq!(
        READ_MID.with(Cell::get),
        after,
        "the read inside the transaction saw the same"
    );
}

thread_local! {
    static VISITED: RefCell<Option<std::path::PathBuf>> = const { RefCell::new(None) };
}

fn find_quit(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let path = VISITED
            .with(|v| v.borrow().clone())
            .ok_or_else(|| CmdError::user("no file"))?;
        let quit = ned_base::CancelToken::detached();
        // Cancel before the directory check so the visit never creates a file buffer.
        quit.cancel();
        ned_core::files::visit::find(&core, inv.view, &path, &quit)
            .await
            .map(drop)
    })
}

#[test]
fn a_quit_visit_leaves_the_window_and_the_next_visit_reads_the_file() {
    let mut h = harness_with(&[("f.txt", "text\n")]);
    VISITED.with(|v| *v.borrow_mut() = Some(h.path("f.txt")));
    define(
        &mut h,
        "test.find_quit",
        Handler::Async(find_quit),
        CmdFlags::empty(),
        "<f6>",
    );
    h.keys("<f6>");
    let visiting = h
        .core()
        .read(|r| r.editor().buffers.by_name("f.txt").is_some())
        .expect("the editor is free");
    assert!(!visiting, "the quit visit left no buffer");
    assert!(h.screen().contains("scratch"), "{}", h.screen());
    h.keys("C-x C-f f.txt RET");
    assert_eq!(h.buffer("f.txt"), "text\n");
}

fn call_named(core: &AsyncCx, name: &str) -> ned_core::command::dispatch::ResolvedCall {
    core.read(|r| {
        let ed = r.editor();
        let frame = ed.focused_frame()?;
        Some(ned_core::command::dispatch::ResolvedCall {
            command: ed.reg.commands.id(name)?,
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
    .expect("the command and a window")
}

#[test]
fn a_caller_can_stop_a_program_lookup_while_the_disk_is_busy() {
    use ned_base::{CancelToken, PoolConfig, Prio};
    use ned_core::command::dispatch::run_outermost_with;

    for name in ["agents.new_here", "server.link_cli", "server.unlink_cli"] {
        if name.starts_with("server.") && ned_platform::cli_link::NOT_NEEDED.is_some() {
            continue;
        }
        let mut h = Harness::new(HarnessOpts {
            cpu: Some(PoolConfig {
                io_workers: 1,
                ..PoolConfig::small()
            }),
            ..HarnessOpts::default()
        })
        .expect("the harness starts");
        h.run("test.lookup", move |core| async move {
            let mut call = call_named(&core, name);
            if name == "agents.new_here" {
                call.prefix = Some(Prefix::Universal(1));
            }
            let cpu = &core.services().cpu;
            let (resume, hold) = std::sync::mpsc::channel::<()>();
            let worker = cpu.run(Prio::Io, CancelToken::never(), move |_| {
                let _ = hold.recv();
            });
            let caller = CancelToken::detached();
            let request = run_outermost_with(&core, call, &caller);
            let disconnect = async {
                while cpu.in_flight() == 1 {
                    tokio::task::yield_now().await;
                }
                caller.cancel();
            };
            let both = futures_util::future::join(request, disconnect);
            let result = tokio::time::timeout(Duration::from_secs(5), both).await;
            drop(resume);
            worker.await.expect("worker released");
            assert!(
                matches!(result, Ok((Err(CmdError::Cancelled), ()))),
                "{name}: {result:?}"
            );
        })
        .expect("the command ended");
    }
}

#[test]
fn a_command_whose_caller_gave_up_before_its_turn_never_runs() {
    let mut h = with_slow(harness());
    define(
        &mut h,
        "test.insert_b",
        Handler::Sync(insert_b),
        CmdFlags::empty(),
        "<f8>",
    );
    let outcome: Rc<RefCell<Option<CmdResult>>> = Rc::default();
    let seen = Rc::clone(&outcome);
    h.run("callers", move |core| async move {
        let first = ned_core::command::dispatch::run_outermost(&core, call_named(&core, "test.slow_insert"));
        let cancel = ned_base::CancelToken::detached();
        let queued = ned_core::command::dispatch::run_outermost_with(
            &core,
            call_named(&core, "test.insert_b"),
            &cancel,
        );
        // A `command.run` caller can cancel before the command's first poll.
        let (first, queued) = futures_util::future::join(first, async {
            cancel.cancel();
            queued.await
        })
        .await;
        *seen.borrow_mut() = Some(queued.map(drop));
        first.map(drop)
    });
    h.advance(Duration::from_millis(30));
    h.settle();
    assert_eq!(h.buffer("scratch"), "A", "the cancelled command never ran");
    assert!(
        matches!(outcome.borrow().as_ref(), Some(Err(CmdError::Cancelled))),
        "{:?}",
        outcome.borrow()
    );
}
