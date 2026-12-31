// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::panic::{self, AssertUnwindSafe};
use std::rc::Rc;
use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts};
use ned_core::AsyncCx;
use ned_core::value::{ScriptError, ScriptFn, Value};
use ned_lua::api::test::core::install_fixtures;
use ned_lua::{UnitOptions, UnitOutcome, Vm, unit};

fn harness() -> Harness {
    Harness::new(HarnessOpts::default()).expect("the harness starts")
}

fn vm(core: &AsyncCx) -> Vm {
    Vm::of(core).expect("the editor has a VM")
}

fn function(core: &AsyncCx, code: &str) -> Rc<dyn ScriptFn> {
    let vm = vm(core);
    let Ok(Value::Script(held)) = vm.eval(core, "fixture.lua", code) else {
        panic!("{code} evaluates to a function");
    };
    vm.function(&held).expect("a function is held as one")
}

#[test]
fn a_script_call_inside_update_is_refused_naming_the_function() {
    let mut h = harness();
    let core = h.core().clone();
    let f = function(&core, "return function() return 1 end");
    // The update boundary resumes a debug assertion with its panic report.
    let call = || h.update(move |cx| f.call(&cx.core(), Vec::new()));
    if cfg!(debug_assertions) {
        let report = ned_base::trace::catch(call).expect_err("the call must panic inside update");
        assert_eq!(report.message, "Lua function fixture.lua:1 called inside update");
        return;
    }
    match call() {
        Err(ScriptError::Reentrant { origin }) => assert_eq!(origin.to_string(), "fixture.lua:1"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn removed_decorations_release_their_lua_data_at_the_next_batch() {
    let mut h = harness();
    let core = h.core().clone();
    let vm = vm(&core);
    vm.eval(
        &core,
        "data.lua",
        r#"
        local ns = ned.decor.namespace("test.data")
        local b = ned.buffer.current()
        local data = {}
        weak = setmetatable({data}, {__mode = "v"})
        local id = ns:add(b, {at = 0, inline = "*", data = data})
        ns:remove(b, id)
        "#,
    )
    .expect("add and remove a decoration");
    ned_base::reaper::barrier();
    h.keys("a");
    vm.lua().gc_collect().expect("collect");
    vm.lua().gc_collect().expect("collect finalizers");
    vm.eval(&core, "data.lua", "assert(weak[1] == nil)")
        .expect("the registry released the data");
}

#[test]
fn held_lua_values_are_released_once_their_last_reference_drops() {
    let mut h = harness();
    let core = h.core().clone();
    let vm = vm(&core);
    let before = vm.held();
    let held = vm
        .eval(&core, "held.lua", "return function() end")
        .expect("a function");
    let copy = held.clone();
    assert_eq!(vm.held(), before + 1);
    drop(held);
    h.keys("a");
    assert_eq!(vm.held(), before + 1, "a clone still refers to it");
    drop(copy);
    h.keys("b");
    assert_eq!(vm.held(), before, "released at the end of the next batch");

    let report = unit::run_source(
        &core,
        "failing.lua",
        br#"ned.command.define("test.gone", { doc = "Rolled back.", run = function() end })
           error("boom")"#,
        &UnitOptions::startup(),
    );
    assert!(!report.ok());
    assert_eq!(report.rolled_back.commands, 1);
    h.keys("c");
    assert_eq!(vm.held(), before, "the rolled-back command released its function");
}

#[test]
fn the_watchdog_interrupts_a_unit_at_its_limit_and_rolls_it_back() {
    let h = harness();
    let core = h.core().clone();
    let mut options = UnitOptions::startup();
    let limit = Duration::from_millis(100);
    options.timeout = Some(limit);
    let report = unit::run_source(
        &core,
        "slow.lua",
        br#"ned.command.define("test.slow", { doc = "Rolled back.", run = function() end })
           ned.keymap.set("global", "<f5>", "test.slow")
           local stop = os.clock() + 20
           while os.clock() < stop do end
           error('the watchdog did not interrupt')"#,
        &options,
    );
    assert_eq!(report.outcome, UnitOutcome::TimedOut { after: limit });
    assert_eq!((report.rolled_back.commands, report.rolled_back.bindings), (1, 1));
    assert_eq!(
        vm(&core).eval(&core, "after.lua", "return 40 + 2"),
        Ok(Value::Int(42))
    );
}

#[test]
fn a_panic_inside_a_unit_ends_it_and_rolls_it_back_before_it_continues() {
    let mut h = harness();
    let core = h.core().clone();
    let vm = vm(&core);
    install_fixtures(&vm).expect("the fixtures install");
    let ran = panic::catch_unwind(AssertUnwindSafe(|| {
        unit::run_source(
            &core,
            "panicky.lua",
            br#"ned.command.define("test.leftover", { doc = "Rolled back.", run = function() end })
               ned.__test.panic("a bug in Rust")"#,
            &UnitOptions::startup(),
        )
    }));
    assert!(ran.is_err(), "the panic continues to the core, which contains it");
    h.settle();
    h.keys("M-x test.leftover RET");
    assert!(
        h.echo().is_some_and(|echo| echo.contains("not defined")),
        "{:?}",
        h.echo()
    );
    let after = |code: &str| match vm.eval(&core, "after.lua", code) {
        Ok(Value::Str(text)) => text,
        other => panic!("{code}: {other:?}"),
    };
    assert!(
        after("return tostring(select(2, pcall(io.open, '/etc/hostname')))")
            .contains("only while startup files load"),
        "the unit's startup-only I/O ended with it"
    );
    assert!(
        after("return tostring(select(2, pcall(require, 'user.missing')))").contains("module not cached")
    );
    assert_eq!(
        &*after("return select(2, pcall(require, 'user.missing')).kind"),
        "not_found",
        "a miss raises not_found"
    );
}

#[test]
fn a_panic_inside_update_that_pcall_catches_leaves_no_half_done_edit() {
    let mut h = harness();
    let core = h.core().clone();
    let vm = vm(&core);
    let b = core
        .read(|r| r.editor().buffers.by_name("scratch"))
        .expect("free")
        .expect("scratch");
    let door = core.clone();
    let buggy = vm
        .lua()
        .create_function(move |_, ()| {
            let _ = door.update(|cx| {
                cx.edit(b)
                    .expect("writable")
                    .insert(0, "half-done ")
                    .expect("insert");
                panic!("a bug inside update, after the first edit");
            });
            Ok(())
        })
        .expect("a function");
    vm.lua().globals().set("buggy", buggy).expect("set");
    let caught = vm.eval(&core, "user.lua", "local ok = pcall(buggy) return ok");
    assert_eq!(caught, Ok(Value::Bool(false)), "the user's pcall caught it");
    // A later update, such as the next key's batch, must not commit the half-done edit.
    h.keys("x");
    let (text, tainted) = core
        .read(|r| {
            let ed = r.editor();
            let t = ed.buffers.get(b).map(|b| b.text().clone()).unwrap_or_default();
            (t.slice(0..t.len()).to_string(), ed.is_tainted())
        })
        .expect("free");
    assert_eq!(text, "x", "the panicked closure's edit was rolled back");
    assert!(tainted, "the editor knows a panic was contained");
}

#[test]
#[cfg(feature = "lua54")]
fn a_task_stalled_in_a_call_that_ignores_its_cancellation_is_aborted_after_the_grace() {
    let mut h = harness();
    let core = h.core().clone();
    let vm = vm(&core);
    install_fixtures(&vm).expect("the fixtures install");
    let report = unit::run_source(
        &core,
        "init.lua",
        br#"closed = false
           ned.command.define("test.start", { doc = "Start a stalled task.", run = function()
             stalled = ned.spawn(function()
               local guard <close> = setmetatable({}, { __close = function() closed = true end })
               ned.__test.stall()
             end, { detached = true, name = "test.stalled" })
           end })
           ned.command.define("test.stop", { doc = "Cancel it.", run = function() stalled:cancel() end })
           ned.keymap.set("global", "<f5>", "test.start")
           ned.keymap.set("global", "<f6>", "test.stop")"#,
        &UnitOptions::startup(),
    );
    assert!(report.ok(), "{:?}", report.lines());
    h.keys("<f5>");
    h.keys("<f6>");
    let check = |code: &str| vm.eval(&core, "check.lua", code);
    assert_eq!(
        check("return stalled.done"),
        Ok(Value::Bool(false)),
        "the cancellation woke the task, and its grace runs"
    );
    h.advance(ned_lua::task::ABORT_AFTER);
    assert_eq!(check("return stalled.done"), Ok(Value::Bool(true)));
    assert_eq!(
        check("return closed"),
        Ok(Value::Bool(true)),
        "closing the aborted coroutine ran its <close> handler"
    );
}

#[test]
#[cfg(feature = "lua54")]
fn an_aborted_task_drops_the_command_it_waited_for() {
    use std::cell::RefCell;

    use futures_util::future::LocalBoxFuture;
    use ned_core::command::{Args, CmdResult, CommandDef, Handler, Invocation};
    use ned_core::registry::{OwnerClass, Registrar};

    thread_local! {
        static HELD: RefCell<Option<Rc<()>>> = const { RefCell::new(None) };
    }
    fn waits(_core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
        let held = HELD.with_borrow(Clone::clone);
        Box::pin(async move {
            std::future::pending::<()>().await;
            drop(held);
            Ok(())
        })
    }
    let held = Rc::new(());
    HELD.set(Some(Rc::clone(&held)));
    let mut h = harness();
    h.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open("test-waits");
        Registrar::new(ed, unit, OwnerClass::User)
            .command(CommandDef::anywhere("test.waits", "Wait.", Handler::Async(waits)))
            .expect("defined");
    });
    let report = unit::run_source(
        h.core(),
        "init.lua",
        br#"ned.command.define("test.start", { doc = "Run it.", run = function()
               -- Keep the suspended coroutine alive even after its task ends.
               waiting = coroutine.create(function() ned.command.run("test.waits") end)
               assert(coroutine.resume(waiting))
           end })
           ned.keymap.set("global", "<f5>", "test.start")"#,
        &UnitOptions::startup(),
    );
    assert!(report.ok(), "{:?}", report.lines());
    h.keys("<f5>");
    assert_eq!(Rc::strong_count(&held), 3, "it waits");
    h.core().services().interrupt.quit.bump();
    h.advance(Duration::from_millis(1));
    assert_eq!(Rc::strong_count(&held), 3, "the script's grace runs");
    h.advance(ned_lua::task::ABORT_AFTER);
    assert_eq!(Rc::strong_count(&held), 2, "it is gone with the script");
}
