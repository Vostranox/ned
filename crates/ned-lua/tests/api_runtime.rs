// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread writes fixtures and reads the ports, not the core"
)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;
use ned_app::assemble::{ServiceContext, ServiceOverrides};
use ned_app::headless::ext::proc;
use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{CancelToken, FrameId, InvocationId, PromptId};
use ned_core::prompt::buffer::{asker_inv, innermost};
use ned_core::runtime::{GateState, TaskScope};
use ned_core::server::{Frontend, focus_frame, open_new_frame};
use ned_core::value::Value;
use ned_lua::Vm;
use ned_lua::unit::{self, UnitOptions};
use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};
use ned_store::{StoreConfig, StoreService};

const PROCESS_LIMIT: Duration = Duration::from_secs(10);

fn harness() -> Harness {
    Harness::new(HarnessOpts::default()).expect("the harness starts")
}

/// Windows needs Git for Windows' POSIX tools first on the jobs' `PATH`.
fn processes() -> Harness {
    let mut h = Harness::new(HarnessOpts {
        services: proc::services(),
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    if let Some(bin) = ned_platform::test_tools::posix_bin() {
        let bin = bin.display().to_string().replace('\\', "/");
        eval(&mut h, &format!("ned.env.path_prepend({bin:?})"));
    }
    h
}

fn eval(h: &mut Harness, code: &str) -> Value {
    let source = code.to_owned();
    h.run("test.lua", move |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, "test.lua", &source)
    })
    .expect("the evaluation ran")
    .unwrap_or_else(|err| panic!("{code}: {err}"))
}

/// Wait predicates cannot run a harness task. The code must not spawn tasks.
fn peek(h: &Harness, code: &str) -> Value {
    let vm = Vm::of(h.core()).expect("the editor has a VM");
    vm.eval(h.core(), "test.lua", code)
        .unwrap_or_else(|err| panic!("{code}: {err}"))
}

fn string(h: &mut Harness, code: &str) -> String {
    match eval(h, code) {
        Value::Str(s) => s.to_string(),
        other => panic!("{code}: a string, got {other:?}"),
    }
}

fn int(h: &mut Harness, code: &str) -> i64 {
    match eval(h, code) {
        Value::Int(n) => n,
        other => panic!("{code}: an integer, got {other:?}"),
    }
}

fn task(h: &mut Harness, body: &str) {
    eval(
        h,
        &format!("ned.spawn(function() {body} end, {{ name = 'test' }})"),
    );
    h.settle();
}

/// A real process may still be running when the harness settles.
fn process_task(h: &mut Harness, body: &str) {
    eval(
        h,
        &format!("done = nil ned.spawn(function() {body} done = true end, {{ name = 'test' }})"),
    );
    h.wait_for(
        |h| matches!(peek(h, "return done"), Value::Bool(true)),
        PROCESS_LIMIT,
    )
    .expect("the task finishes");
}

#[test]
fn ned_all_returns_every_result_and_ned_any_cancels_its_losers() {
    let mut h = harness();
    task(
        &mut h,
        r#"
        local r = ned.all { function() ned.sleep(10) return "a" end, ned.spawn(function() return "b" end) }
        all = r[1] .. r[2] .. r.n
        local supplied=ned.spawn(function() ned.sleep(10) return "alive" end)
        assert(not pcall(ned.all,{supplied,function() error("other") end}))
        survivor=supplied:await()
        local i, v = ned.any {
          function() ned.sleep(5) return "fast" end,
          function() local ok, err = pcall(ned.sleep, 50) loser = tostring(err) end,
        }
        any = i .. v
        local ok, err = pcall(ned.all, {
          function() error("member boom") end,
          function() local ok, err = pcall(ned.sleep, 100) sibling = tostring(err) end,
        })
        failed = tostring(err)
        invalid = tostring(select(2, pcall(ned.all, { function() ned.sleep(1) started = true end, 42 })))
        ned.sleep(5)
        "#,
    );
    assert_eq!(string(&mut h, "return all"), "ab2");
    assert_eq!(string(&mut h, "return survivor"), "alive");
    assert!(
        string(&mut h, "return invalid").contains("element 2 (integer) is not a function"),
        "{}",
        string(&mut h, "return invalid")
    );
    assert!(
        matches!(eval(&mut h, "return started"), Value::Nil),
        "an invalid list starts none of its functions"
    );
    assert_eq!(string(&mut h, "return any"), "1fast");
    assert!(
        string(&mut h, "return loser").contains("cancelled"),
        "the loser of ned.any was cancelled"
    );
    assert!(string(&mut h, "return failed").contains("member boom"));
    assert!(
        string(&mut h, "return sibling").contains("cancelled"),
        "a failing member cancels the others"
    );
}

#[test]
fn concurrent_commands_keep_the_callers_view_buffer_and_prefix() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        local first = ned.view.current()
        local other = first:split()
        other:set_buffer(ned.buffer.create { name = "second" })
        local function define(name, run)
          ned.command.define(name, { doc = "Check the caller.", run = run })
        end
        seen = {}
        define("test.record", function(cx)
          table.insert(seen, { cx.view.id, cx.buffer.id, cx.prefix })
        end)
        define("test.wait", function()
          ned.spawn(function()
            ned.sleep(10)
            ned.command.run("test.record")
          end):await()
        end)
        define("test.outer", function()
          local child = ned.spawn(function()
            ned.command.run("test.wait", nil, { view = other, prefix = 7 })
          end)
          ned.sleep(1)
          ned.command.run("test.record")
          child:await()
          outer_ok = seen[1][1] == first.id and seen[1][2] == first.buffer.id and seen[1][3] == 3
          child_ok = seen[2][1] == other.id and seen[2][2] == other.buffer.id and seen[2][3] == 7
        end)
        ned.spawn(function() ned.command.run("test.outer", nil, { view = first, prefix = 3 }) end)
        "#,
    );
    h.settle();
    eval(&mut h, "assert(outer_ok and child_ok)");
}

#[test]
fn a_commands_tasks_edit_in_its_undo_node() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        ned.command.define("test.spawning", {
          doc = "Insert from the command and from the tasks it spawns.",
          run = function(cx)
            cx.buffer:insert("a")
            ned.spawn(function() ned.sleep(5) cx.buffer:insert("b") end):await()
            ned.all { function() cx.buffer:insert("c") end }
          end,
        })
        ned.keymap.set("global", "<f5>", "test.spawning")
        "#,
    );
    h.keys("<f5>");
    h.settle();
    assert_eq!(h.buffer("scratch"), "abc");
    h.keys("M-x undo.undo RET");
    assert_eq!(h.buffer("scratch"), "", "one undo node");
}

#[test]
fn a_quit_cancels_a_commands_tasks_cooperatively() {
    let mut h = harness();
    // LuaJIT lacks Lua 5.4's `<close>` syntax.
    let guard = if cfg!(feature = "luajit") {
        ""
    } else {
        "local guard <close> = setmetatable({}, { __close = function() closed = true end })"
    };
    eval(
        &mut h,
        &format!(
            r#"
            ned.command.define("test.waits", {{
              doc = "Spawn two tasks and wait for both.",
              run = function()
                catching = ned.spawn(function()
                  {guard}
                  local ok, err = pcall(ned.sleep, 600000)
                  caught = tostring(err)
                end)
                plain = ned.spawn(function() ned.sleep(600000) end)
                ned.all {{ catching, plain }}
              end,
            }})
            ned.keymap.set("global", "<f6>", "test.waits")
            "#
        ),
    );
    h.keys("<f6>");
    eval(
        &mut h,
        r#"
        ned.spawn(function()
          local ok, err = pcall(plain.await, plain)
          awaited = tostring(err)
        end, { detached = true })
        "#,
    );
    h.keys("C-g");
    h.advance(Duration::from_secs(700));
    h.settle();
    let caught = string(&mut h, "return tostring(caught)");
    assert!(
        caught.contains("cancelled"),
        "the pending call failed with cancelled: {caught}"
    );
    if cfg!(not(feature = "luajit")) {
        assert!(
            matches!(eval(&mut h, "return closed"), Value::Bool(true)),
            "the task unwound through its <close> handler"
        );
    }
    assert!(
        matches!(
            eval(&mut h, "return catching.done and plain.done"),
            Value::Bool(true)
        ),
        "both tasks ended"
    );
    let awaited = string(&mut h, "return tostring(awaited)");
    assert!(
        awaited.contains("cancelled"),
        "a detached awaiter hears the end: {awaited}"
    );
    let result = string(&mut h, "return tostring(select(2, pcall(plain.result, plain)))");
    assert!(result.contains("cancelled"), "{result}");
}

#[test]
fn quit_stops_a_join_after_the_input_gate_opens() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        local function wait()
          local ok, err = pcall(ned.sleep, 60000)
          caught = not ok and err.kind == "cancelled"
          return 42
        end
        local function join()
          if kind == "await" then ned.spawn(wait):await() else ned[kind] { wait } end
          ned.buffer.current():insert("continued")
        end
        ned.command.define("test.join", {
          doc = "Wait for another task.",
          run = function()
            local ok, err = pcall(join)
            stopped = not ok and err.kind == "cancelled"
          end,
        })
        ned.keymap.set("global", "<f6>", "test.join")
        "#,
    );
    for kind in ["await", "all", "any"] {
        eval(&mut h, &format!("kind = '{kind}' stopped, caught = false, false"));
        h.keys("<f6>").advance(Duration::from_millis(250));
        h.update(|cx| assert!(cx.gate().open() && !cx.gate().is_idle()));
        h.interrupt();
        eval(&mut h, "assert(stopped and caught, kind)");
        assert_eq!(h.buffer("scratch"), "", "{kind}");
    }
}

#[test]
fn idle_timer_remembers_typing_during_its_callback_but_ignores_its_own_commands() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        runs = 0
        timer = ned.timer.idle(10, function()
          runs = runs + 1
          if runs == 1 then ned.sleep(30) end
          ned.command.run("move.buffer_end")
        end)
        "#,
    );
    h.advance(Duration::from_millis(10));
    assert_eq!(int(&mut h, "return runs"), 1);
    h.type_text("ab").advance(Duration::from_millis(30));
    assert_eq!(int(&mut h, "return timer.runs"), 2);
    h.advance(Duration::from_millis(10));
    eval(&mut h, "assert(runs == 2) timer:stop()");
}

#[test]
fn independent_lua_commands_and_macro_input_start_a_new_idle_period() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        timer = ned.timer.idle(10, function()
          ned.spawn(function() ned.command.run("move.buffer_end") end):await()
        end)
        "#,
    );
    h.advance(Duration::from_millis(10));
    assert_eq!(int(&mut h, "return timer.runs"), 1);
    h.advance(Duration::from_millis(10));
    assert_eq!(int(&mut h, "return timer.runs"), 1);
    eval(
        &mut h,
        r#"ned.spawn(function() ned.command.run("move.buffer_start") end)"#,
    );
    h.advance(Duration::from_millis(10));
    assert_eq!(int(&mut h, "return timer.runs"), 2);
    for key in ["a", "b", "c"] {
        h.replay(key).advance(Duration::from_millis(7));
        assert_eq!(int(&mut h, "return timer.runs"), 2);
    }
    h.advance(Duration::from_millis(3));
    eval(&mut h, "assert(timer.runs == 3) timer:stop()");
}

#[test]
fn timer_ticks_do_not_grow_the_units_rollback_list() {
    let mut h = harness();
    let unit = h
        .run("timer", |core| async move {
            let (report, unit) = unit::run_source_unit(
                &core,
                "init.lua",
                b"ticks = 0 ned.timer.every(10, function() ned.spawn(function() ticks = ticks+1 end) end)",
                &UnitOptions::startup(),
            );
            assert!(report.ok(), "{:?}", report.lines());
            unit.expect("live unit")
        })
        .expect("timer installed");
    let before = h.update(|cx| cx.editor().units.registrations(unit));
    for _ in 0..3 {
        h.advance(Duration::from_millis(10));
    }
    assert_eq!(int(&mut h, "return ticks"), 3);
    assert_eq!(h.update(|cx| cx.editor().units.registrations(unit)), before);
}

#[test]
fn stopping_a_timer_lets_its_callback_finish_but_rollback_cancels_it() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        timer = ned.timer.every(5, function()
          timer:stop()
          ned.sleep(10)
          finished = true
        end)
        ned.config.eval([[
          ned.timer.after(5, function()
            waiting = true
            local ok, err = pcall(ned.sleep, 10)
            cancelled = not ok and err.kind == "cancelled"
          end)
        ]], { name = "timer" })
        "#,
    );
    h.advance(Duration::from_millis(5));
    eval(
        &mut h,
        "assert(waiting and not timer.active) ned.config.eval('', {name='timer'})",
    );
    h.advance(Duration::from_millis(10));
    eval(&mut h, "assert(cancelled and finished and timer.runs == 1)");
}

#[test]
fn rollback_cancels_running_event_handlers_even_after_a_once_subscription_was_spent() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        started, stopped = 0, 0
        ned.config.eval([[
          local function wait()
            started = started + 1
            local ok, err = pcall(ned.sleep, 60000)
            if not ok and err.kind == "cancelled" then stopped = stopped + 1 end
          end
          ned.on("test.ping", wait, { async = true })
          ned.on("test.ping", wait, { async = true, once = true })
        ]], { name = "events" })
        ned.emit("test.ping")
        "#,
    );
    eval(
        &mut h,
        "assert(started == 2) ned.config.eval('', {name='events'})",
    );
    h.settle();
    assert_eq!(int(&mut h, "return stopped"), 2);
}

#[test]
fn an_optional_remote_watch_keeps_the_startup_unit_without_subscribing() {
    let mut h = harness();
    let before = h.core().services().watch.subscriptions();
    let report = unit::run_source(
        h.core(),
        "init.lua",
        br#"
        ned.command.define("user.keep", {doc = "Keep this command.", run = function() end})
        local dir, fn = "/ssh:host:/project", function() end
        local ok, result = pcall(ned.fs.watch, dir, fn)
        assert(not ok and result.kind == "unsupported", tostring(result))
        "#,
        &UnitOptions::startup(),
    );
    assert!(report.ok(), "{:?}", report.lines());
    eval(&mut h, "assert(ned.command.describe('user.keep'))");
    assert_eq!(h.core().services().watch.subscriptions(), before);
}

#[test]
fn files_are_read_written_listed_and_capped_off_the_core() {
    let mut h = harness();
    let dir = h.path("fs");
    task(
        &mut h,
        &format!(
            r#"
            local dir = {dir:?}
            ned.fs.write(dir .. "/a.txt", "hello", {{ create_parents = true }})
            ned.fs.write(dir .. "/b.txt", ("x"):rep(100))
            read = ned.fs.read(dir .. "/a.txt")
            local stat = ned.fs.stat(dir .. "/b.txt")
            size = stat.kind .. stat.size
            missing = ned.fs.stat(dir .. "/none") == nil
            local names = {{}}
            for _, entry in ipairs(ned.fs.list(dir)) do names[#names + 1] = entry.name end
            listed = table.concat(names, " ")
            capped = tostring(select(2, pcall(ned.fs.read, dir .. "/b.txt", {{ max = 10 }})))
            absent = tostring(select(2, pcall(ned.fs.read, dir .. "/none")))
            relative = tostring(select(2, pcall(ned.fs.read, "relative.txt")))
            procfs = tostring(select(2, pcall(ned.fs.read, "/proc/self/status", {{ max = 10 }})))
            device = tostring(select(2, pcall(ned.fs.read, "/dev/zero")))
            directory = tostring(select(2, pcall(ned.fs.read, dir)))
            "#,
            dir = dir.to_string_lossy()
        ),
    );
    // `stat` reports zero bytes for this nonempty procfs file.
    if Path::new("/proc/self/status").is_file() {
        let procfs = string(&mut h, "return procfs");
        assert!(
            procfs.contains("more than 10"),
            "a file stat cannot size is capped once read: {procfs}"
        );
    }
    // Windows has no /dev: there only the directory is refused.
    let refused: &[&str] = if !ned_platform::RUNNING_ON_WINDOWS {
        &["device", "directory"]
    } else {
        &["directory"]
    };
    for refused in refused {
        let message = string(&mut h, &format!("return {refused}"));
        assert!(message.contains("not a regular file"), "{refused}: {message}");
    }
    assert_eq!(string(&mut h, "return read"), "hello");
    assert_eq!(string(&mut h, "return size"), "file100");
    assert!(matches!(eval(&mut h, "return missing"), Value::Bool(true)));
    assert_eq!(string(&mut h, "return listed"), "a.txt b.txt");
    let capped = string(&mut h, "return capped");
    assert!(capped.contains("holds 100 bytes, more than 10"), "{capped}");
    assert!(string(&mut h, "return absent").contains("none"));
    assert!(
        string(&mut h, "return relative").contains("absolute"),
        "{}",
        string(&mut h, "return relative")
    );
}

#[test]
fn directories_added_to_the_path_reach_children_and_the_lookup_of_their_programs() {
    if !ned_platform::test_tools::unix_only(
        "Its probe is a #! shell script run as a program, and HOME and ':' are the Unix PATH's.",
    ) {
        return;
    }
    let mut h = processes();
    let bin = h.path("tools");
    fs::create_dir_all(&bin).expect("the fixture");
    let probe = bin.join("ned-path-probe");
    fs::write(&probe, "#!/bin/sh\nprintf '%s' \"$PATH\"\n").expect("the probe");
    ned_platform::test_tools::set_mode(&probe, 0o755).expect("executable");
    process_task(
        &mut h,
        &format!(
            r#"
            ned.env.path_append("~/ned-test-last")
            ned.env.path_prepend("~/ned-test-lua")
            lua_path = ned.env.get("PATH")
            ned.env.path_append("~/ned-test-lua")
            kept = ned.env.get("PATH")
            ned.opt.env.path_append = {{ {bin:?} }}
            ned.opt.env.path_prepend = {{ "~/ned-test-first" }}
            probed = ned.job.run({{ "ned-path-probe" }}).stdout
            ned.opt.env.path_append = {{}}
            gone = select(2, pcall(ned.job.run, {{ "ned-path-probe" }}))
            "#,
        ),
    );
    let home = std::env::var("HOME").expect("a home directory");
    let lua_path = string(&mut h, "return lua_path");
    assert!(
        lua_path.starts_with(&format!("{home}/ned-test-lua:")),
        "{lua_path}"
    );
    assert!(
        lua_path.ends_with(&format!(":{home}/ned-test-last")),
        "{lua_path}"
    );
    assert_eq!(
        string(&mut h, "return kept"),
        lua_path,
        "a directory on the PATH stays where it is"
    );
    let probed = string(&mut h, "return probed");
    assert!(
        probed.starts_with(&format!("{home}/ned-test-first:{home}/ned-test-lua:")),
        "{probed}"
    );
    assert!(
        probed.ends_with(&format!(":{home}/ned-test-last:{}", bin.display())),
        "{probed}"
    );
    let gone = string(&mut h, "return tostring(gone)");
    assert!(gone.contains("ned-path-probe"), "no longer found: {gone}");
}

#[test]
fn a_lua_jobs_inherited_session_markers_follow_platform_case_rules() {
    let mut services = proc::services();
    services.jobs = Some(Arc::new(|cx| {
        let mut base = cx.env.build(ned_proc::ChildContext::External, &[]);
        base.extend(ned_platform::test_tools::posix_env());
        base.extend([
            ("Ned_Token".into(), "outer".into()),
            ("VsCode_Marker".into(), "parent".into()),
        ]);
        ned_proc::Jobs::start(cx.rt.clone(), Arc::new(ned_proc::EnvPolicy::new(base))).expect("jobs")
    }));
    let mut h = Harness::new(HarnessOpts {
        services,
        ..HarnessOpts::default()
    })
    .expect("editor");
    process_task(
        &mut h,
        r#"
        markers = ned.job.run({"sh", "-c", [[printf '%s/%s' "$Ned_Token" "$VsCode_Marker"]]}).stdout
    "#,
    );
    let expected = if ned_platform::RUNNING_ON_WINDOWS {
        "/"
    } else {
        "outer/parent"
    };
    assert_eq!(string(&mut h, "return markers"), expected);
}

#[test]
fn quit_still_stops_a_lua_job_after_the_input_gate_opens() {
    let mut h = processes();
    eval(
        &mut h,
        r#"
        ned.command.define("test.long_job", {
          doc = "Wait for a job.",
          run = function()
            local ok, err = pcall(ned.job.run, {"sleep", "60"})
            stopped = not ok and err.kind == "cancelled"
          end,
        })
        ned.keymap.set("global", "<f6>", "test.long_job")
        "#,
    );
    h.keys("<f6>").advance(Duration::from_millis(250));
    h.update(|cx| assert!(cx.gate().open() && !cx.gate().is_idle()));
    h.interrupt();
    h.wait_for(|h| h.core().services().jobs.list().is_empty(), PROCESS_LIMIT)
        .expect("the child exits");
    eval(&mut h, "assert(stopped)");
}

#[test]
fn job_run_collects_caps_and_streams_output() {
    let mut h = processes();
    h.type_text(">");
    process_task(
        &mut h,
        r#"
        local r = ned.job.run({ "sh", "-c", "printf hello; printf oops >&2; exit 3" })
        ran = r.code .. " " .. r.stdout .. " " .. r.stderr
        capped = tostring(select(2, pcall(ned.job.run, { "sh", "-c", "head -c 5000 /dev/zero" }, { max_output = 1000 })))
        local buf = ned.buffer.current()
        local streamed = ned.job.run({ "sh", "-c", "printf 'one\ntwo\n'" }, { stdout = buf })
        sunk = #streamed.stdout .. " " .. buf:text()
        missing = tostring(select(2, pcall(ned.job.run, { "/nonexistent/ned-test" }, { stdout = buf })))
        local started = os.time()
        stopped = tostring(select(2, pcall(ned.job.run, { "sh", "-c", "head -c 100000 /dev/zero; sleep 30" }, { max_output = 1000 })))
        stopped_after = os.time() - started
        "#,
    );
    let missing = string(&mut h, "return missing");
    assert!(
        missing.contains("ned.job.run") && !missing.contains("code"),
        "a program that cannot start raises with stdout = buf too: {missing}"
    );
    assert!(string(&mut h, "return stopped").contains("max_output"));
    assert!(
        int(&mut h, "return stopped_after") < 10,
        "output past max_output stops the job at once"
    );
    assert_eq!(
        string(&mut h, "return ran"),
        "3 hello oops",
        "a non-zero exit is no error"
    );
    let capped = string(&mut h, "return capped");
    assert!(
        capped.contains("too_large") || capped.contains("1000"),
        "{capped}"
    );
    assert_eq!(
        string(&mut h, "return sunk"),
        "0 >one\ntwo\n",
        "stdout = buf streams into the buffer"
    );
    h.keys("M-x undo.buffer RET");
    assert_eq!(h.buffer("scratch"), ">");
    h.keys("M-x undo.buffer RET");
    assert_eq!(h.buffer("scratch"), "");
}

#[test]
fn rolling_back_a_job_stops_its_output_callback_and_skips_its_exit_callback() {
    let mut h = processes();
    eval(
        &mut h,
        r#"
        ned.config.eval([[
          job = ned.job.spawn {
            cmd = { "sh", "-c", "printf ready; read line" },
            on_stdout = function()
              waiting = true
              local ok, err = pcall(ned.sleep, 60000)
              stopped = not ok and err.kind == "cancelled"
            end,
            on_exit = function() restarted = true end,
          }
        ]], { name = "job" })
        "#,
    );
    h.wait_for(
        |h| matches!(peek(h, "return waiting"), Value::Bool(true)),
        PROCESS_LIMIT,
    )
    .expect("the output callback starts");
    eval(&mut h, "ned.config.eval('', {name='job'})");
    h.wait_for(
        |h| matches!(peek(h, "return job.done"), Value::Bool(true)),
        PROCESS_LIMIT,
    )
    .expect("the job ends");
    h.settle();
    eval(&mut h, "assert(stopped and not restarted)");
}

/// Holds the first `stat` or `read` of a path that ends with `suffix` until `release` is cancelled.
struct HeldPath {
    inner: Arc<dyn Vfs>,
    suffix: &'static str,
    entered: Arc<AtomicBool>,
    release: CancelToken,
}

impl HeldPath {
    fn held<'a, T: Send + 'a>(&'a self, path: &Path, call: BoxFuture<'a, T>) -> BoxFuture<'a, T> {
        if !path.ends_with(self.suffix) || self.entered.swap(true, Ordering::SeqCst) {
            return call;
        }
        Box::pin(async move {
            self.release.cancelled().await;
            call.await
        })
    }
}

impl Vfs for HeldPath {
    fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.held(path, self.inner.read(path))
    }

    fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        self.held(path, self.inner.stat(path))
    }

    fn canonicalize(&self, path: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        self.inner.canonicalize(path)
    }

    fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.inner.list_dir(path)
    }

    fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.inner.save(p, data, request)
    }
}

fn visit_project(toml: &str, services: ServiceOverrides) -> Harness {
    let mut h = Harness::new(HarnessOpts {
        files: vec![
            ("held/.ned/project.toml".into(), toml.into()),
            ("held/main.c".into(), String::new()),
        ],
        services,
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    let file = h.path("held/main.c");
    let open = format!("ned.command.run('file.find', {{ {:?} }})", file.to_string_lossy());
    task(&mut h, &open);
    assert!(h.screen().contains("Trust "), "{}", h.screen());
    h
}

/// Clear `entered` after the visit to hold the next command's read of project.toml.
fn visit_with_held_read(toml: &str) -> (Harness, Arc<AtomicBool>, CancelToken) {
    let entered = Arc::new(AtomicBool::new(true));
    let release = CancelToken::detached();
    let (seen, held) = (Arc::clone(&entered), release.clone());
    let h = visit_project(
        toml,
        ServiceOverrides {
            vfs: Some(Arc::new(move |inner| {
                Arc::new(HeldPath {
                    inner,
                    suffix: "held/.ned/project.toml",
                    entered: Arc::clone(&seen),
                    release: held.clone(),
                })
            })),
            ..ServiceOverrides::default()
        },
    );
    (h, entered, release)
}

/// The next command must be able to read while the cancelled reads are still blocked.
#[test]
fn the_interrupt_key_stops_a_command_that_waits_for_a_projects_files() {
    let (mut h, entered, release) = visit_with_held_read("name = 'tool'\n");
    let dir = h.path("held");
    h.keys("M-n");
    eval(
        &mut h,
        &format!(
            r#"
            dir = {:?}
            ned.command.define("test.load", {{ doc = "Load the project.", run = function()
              local ok, err = pcall(ned.project.load, dir)
              loaded = ok and "loaded" or tostring(err)
            end }})
            ned.keymap.set("global", "<f5>", "test.load")
            ned.keymap.set("global", "<f6>", "project.trust")
            "#,
            dir.to_string_lossy()
        ),
    );
    for key in ["<f5>", "<f6>"] {
        entered.store(false, Ordering::SeqCst);
        h.keys(key);
        h.wait_for(|_| entered.load(Ordering::SeqCst), PROCESS_LIMIT)
            .expect("the command's read is held");
        h.advance(Duration::from_millis(250));
        let screen = h.screen();
        assert!(screen.contains("Reading the project files"), "{key}: {screen}");
        h.interrupt();
        h.advance(Duration::ZERO);
        let screen = h.screen();
        assert!(!screen.contains("Reading the project files"), "{key}: {screen}");
    }
    let loaded = string(&mut h, "return tostring(loaded)");
    assert!(loaded.contains("cancelled"), "{loaded}");
    let untrusted = "return ned.project.info(dir).untrusted[1] or 'trusted'";
    assert_eq!(
        string(&mut h, untrusted),
        "project.toml",
        "the stopped project.trust decided nothing"
    );
    h.keys("<f6>");
    assert_eq!(string(&mut h, untrusted), "trusted");
    release.cancel();
}

/// Changing trust settings must not revive an older save through the symlink.
#[test]
fn a_replaced_project_lua_never_runs() {
    let entered = Arc::new(AtomicBool::new(true));
    let release = CancelToken::detached();
    let (seen, held) = (Arc::clone(&entered), release.clone());
    let mut h = Harness::new(HarnessOpts {
        files: vec![(
            "app/.ned/project.lua".into(),
            "runs = (runs or '') .. 'a'\n".into(),
        )],
        services: ServiceOverrides {
            vfs: Some(Arc::new(move |inner| {
                Arc::new(HeldPath {
                    inner,
                    suffix: "app/.ned/project.lua",
                    entered: Arc::clone(&seen),
                    release: held.clone(),
                })
            })),
            ..ServiceOverrides::default()
        },
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    let (app, link) = (h.path("app"), h.path("app-link"));
    if !ned_platform::test_tools::symlink_or_skip(&app, &link) {
        return;
    }
    eval(
        &mut h,
        &format!(
            r#"
            ned.opt.project.trusted_dirs = {{ {:?} }}
            function save(name)
              local b = ned.buffer.current()
              b:delete(0, b:len())
              b:insert(0, "runs = (runs or '') .. '" .. name .. "'\n")
              ned.command.run("file.save")
            end
            "#,
            app.to_string_lossy()
        ),
    );
    let lua = app.join(".ned/project.lua");
    task(
        &mut h,
        &format!("ned.command.run('file.find', {{ {:?} }})", lua.to_string_lossy()),
    );
    task(&mut h, &format!("ned.project.load({:?})", link.to_string_lossy()));
    assert_eq!(string(&mut h, "return runs"), "a", "once for both names");
    entered.store(false, Ordering::SeqCst);
    eval(&mut h, "ned.spawn(function() save('b') end)");
    h.wait_for(|_| entered.load(Ordering::SeqCst), PROCESS_LIMIT)
        .expect("the read of the first save is held");
    eval(&mut h, "ned.spawn(function() save('c') end)");
    h.advance(Duration::ZERO);
    release.cancel();
    h.settle();
    assert_eq!(string(&mut h, "return runs"), "ac");
    for settings in ["safe_only", "trusted"] {
        task(&mut h, &format!("ned.opt.project.settings = '{settings}'"));
    }
    assert_eq!(string(&mut h, "return runs"), "acc", "the text of now, once");
}

#[test]
fn a_project_without_a_name_left_takes_its_lua_back() {
    let defines = |name: &str| {
        format!("ned.command.define('test.of_{name}', {{ doc = 'Do nothing.', run = function() end }})\n")
    };
    let mut h = Harness::new(HarnessOpts {
        files: vec![
            ("one/.ned/project.lua".into(), defines("one")),
            (
                "one/.ned/project.toml".into(),
                "name = 'first'\n[options]\n'files.editorconfig' = false\n[env]\nLEVEL = '1'\n".into(),
            ),
            ("two/.ned/project.lua".into(), defines("two")),
        ],
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    let (one, two) = (h.path("one"), h.path("two"));
    let links = [h.path("link-a"), h.path("link-b")];
    eval(
        &mut h,
        &format!(
            "ned.opt.project.trusted_dirs = {{ {:?}, {:?} }}",
            one.to_string_lossy(),
            two.to_string_lossy()
        ),
    );
    let load =
        |h: &mut Harness, link: &Path| task(h, &format!("ned.project.load({:?})", link.to_string_lossy()));
    let defined = |h: &mut Harness| {
        ["one", "two"].map(|name| {
            let command = format!("return ned.command.describe('test.of_{name}') ~= nil");
            eval(h, &command) == Value::Bool(true)
        })
    };
    let settings = |h: &mut Harness, link: &Path| {
        h.update(|cx| {
            let scope = ned_core::option::OptScope::Project(link.to_path_buf());
            let env = ned_core::project::config::environment(cx.editor(), link);
            let options = ned_core::option::store::held_ids(cx.editor(), &scope);
            (env.len(), options.len())
        })
    };
    for link in &links {
        if !ned_platform::test_tools::symlink_or_skip(&one, link) {
            return;
        }
        load(&mut h, link);
        assert_eq!(settings(&mut h, link), (1, 1));
    }
    assert_eq!(defined(&mut h), [true, false]);
    for (link, left) in links.iter().zip([[true, true], [false, true]]) {
        ned_platform::fs::ops::remove_file(link).expect("the link goes");
        assert!(ned_platform::test_tools::symlink_or_skip(&two, link));
        load(&mut h, link);
        assert_eq!(settings(&mut h, link), (0, 0));
        assert_eq!(defined(&mut h), left);
    }
    task(&mut h, "ned.opt.project.settings = 'off'");
    assert_eq!(defined(&mut h), [false, false]);
    task(&mut h, "ned.opt.project.settings = 'trusted'");
    assert_eq!(defined(&mut h), [false, true]);
}

/// Leave the question open and work on the same file in another frame.
fn leave_question(h: &mut Harness) -> (FrameId, PromptId, InvocationId) {
    h.update(|cx| {
        let ed = cx.editor();
        let first = ed.focused_frame().expect("first frame");
        let question = innermost(ed, first).expect("a question");
        let owner = asker_inv(ed, question).expect("the question has an owner");
        let buffer = ed.buffers.by_name("main.c").expect("the file");
        let second = open_new_frame(cx, Frontend::Gui, Some(buffer)).expect("second frame");
        assert!(focus_frame(cx.editor(), second));
        (first, question, owner)
    })
}

fn answer_visit(h: &mut Harness, first: FrameId, question: PromptId, key: &str) {
    h.update(|cx| {
        assert_eq!(innermost(cx.editor(), first), Some(question));
        assert!(focus_frame(cx.editor(), first));
    });
    h.settle().keys(key).settle();
    assert!(
        h.update(|cx| cx.editor().prompts.is_empty()),
        "no further prompt opens"
    );
    assert!(h.core().activity().gate_idle, "the visit ended");
}

const BUILD_TASK: &str = "[[tasks]]\nname = 'build'\ncmd = 'make'\n";

fn run_task_past_timeout(h: &mut Harness, entered: &AtomicBool, release: &CancelToken) {
    use ned_core::redisplay::modeline::activity;

    entered.store(false, Ordering::SeqCst);
    h.keys("<f6>");
    h.wait_for(|_| entered.load(Ordering::SeqCst), PROCESS_LIMIT)
        .expect("the command's read is held");
    assert_eq!(
        h.update(|cx| cx.gate().holder()).as_deref(),
        Some("project.run_task")
    );
    h.advance(Duration::from_millis(250));
    let reading = |h: &Harness| {
        h.core()
            .read(|r| activity(r.editor(), "project.load").is_some())
            .expect("free")
    };
    assert!(
        h.core().activity().gate_open && reading(h),
        "the read outlasted the gate"
    );
    release.cancel();
    h.wait_for(|h| !reading(h), PROCESS_LIMIT)
        .expect("the command finished reading");
}

fn joining_task(
    h: &mut Harness,
    first: FrameId,
    question: PromptId,
    owner: InvocationId,
    state: GateState,
) -> InvocationId {
    h.wait_for(|h| h.core().activity().gate_open, PROCESS_LIMIT)
        .expect("the command joined the question");
    let run = h
        .core()
        .live_tasks()
        .into_iter()
        .find_map(|(name, scope)| match scope {
            TaskScope::Foreground(id) if &*name == "project.run_task" && id != owner => Some(id),
            _ => None,
        })
        .expect("project.run_task is still waiting");
    h.update(|cx| {
        assert!(cx.gate().open() && cx.is_running(run));
        assert_eq!(cx.gate().state(run), Some(state));
        assert_eq!(cx.editor().prompts.len(), 1);
        assert_eq!(innermost(cx.editor(), first), Some(question));
    });
    run
}

/// After the input gate opens, quit must still stop the command without closing the visit's question.
#[test]
fn the_interrupt_key_stops_a_command_that_joined_a_question() {
    let (mut h, entered, release) = visit_with_held_read(BUILD_TASK);
    eval(&mut h, "ned.keymap.set('global', '<f6>', 'project.run_task')");
    let (first, question, visit) = leave_question(&mut h);
    let interrupt = |h: &mut Harness, state| {
        let run = joining_task(h, first, question, visit, state);
        h.interrupt();
        h.update(|cx| {
            assert!(!cx.is_running(run), "the joining command ended");
            assert_eq!(cx.gate().state(run), None);
            assert_eq!(cx.gate().state(visit), Some(GateState::Prompting(1)));
            assert_eq!(innermost(cx.editor(), first), Some(question));
        });
    };

    // Joining the question opens the gate without waiting for the timeout.
    h.keys("<f6>");
    interrupt(&mut h, GateState::Prompting(1));

    // Let the gate expire during the read, then interrupt only after the read has finished.
    run_task_past_timeout(&mut h, &entered, &release);
    interrupt(&mut h, GateState::Background);

    answer_visit(&mut h, first, question, "M-y");
    assert_eq!(
        int(&mut h, "return #ned.project.info().tasks"),
        1,
        "the visit's answer counted"
    );
}

#[test]
fn the_interrupt_key_closes_the_cancelled_commands_trust_question() {
    let (mut h, entered, release) = visit_with_held_read(BUILD_TASK);
    eval(&mut h, "ned.keymap.set('global', '<f6>', 'project.run_task')");
    h.keys("M-y").settle();
    assert_eq!(int(&mut h, "return #ned.project.info().tasks"), 1);
    h.fixture()
        .write("held/.ned/project.toml", &BUILD_TASK.replace("make", "make all"))
        .expect("change just the task");
    h.settle();

    // A busy core gets a tagged interrupt. No prompt.abort command will run.
    run_task_past_timeout(&mut h, &entered, &release);
    let owner = h.update(|cx| {
        let reader = cx.reader();
        let ed = reader.editor();
        let prompt = innermost(ed, ed.focused_frame().expect("first frame")).expect("the command asks");
        assert!(
            ned_core::prompt::buffer::label(ed, prompt)
                .expect("label")
                .starts_with("Trust the changed ")
        );
        let owner = asker_inv(ed, prompt).expect("command");
        assert!(cx.is_running(owner));
        assert_eq!(cx.gate().state(owner), Some(GateState::Background));
        owner
    });
    let interrupt = Arc::clone(&h.core().services().interrupt);
    let before = interrupt.seq();
    let busy = interrupt.busy();
    h.interrupt();
    drop(busy);
    assert_eq!(interrupt.seq(), before + 1, "the UI tagged the key");
    h.update(|cx| {
        assert!(!cx.is_running(owner));
        assert!(cx.gate().is_idle() && cx.editor().prompts.is_empty());
    });
    assert_eq!(int(&mut h, "return #ned.project.info().tasks"), 0);

    // A fresh command must be able to reserve the same question. This time a second command joins.
    h.keys("<f6>");
    h.wait_for(|h| h.core().activity().gate_open, PROCESS_LIMIT)
        .expect("the command asked again");
    let (first, question, owner) = leave_question(&mut h);
    assert!(h.update(|cx| cx.is_running(owner)));
    h.keys("<f6>");
    let waiter = joining_task(&mut h, first, question, owner, GateState::Prompting(1));
    h.interrupt();
    h.update(|cx| {
        assert!(!cx.is_running(owner) && !cx.is_running(waiter));
        assert!(cx.gate().is_idle() && cx.editor().prompts.is_empty());
    });
    assert_eq!(int(&mut h, "return #ned.project.info().tasks"), 0);
}

#[test]
fn the_interrupt_key_stops_a_shell_launch_waiting_for_trust_in_another_frame() {
    for (answer, untrusted) in [("M-y", 0), ("M-n", 1)] {
        let mut h = visit_project("[env]\nLEVEL = '14'\n", proc::services());
        eval(&mut h, "ned.keymap.set('global', '<f6>', 'shell.async_project')");
        let (first, question, _) = leave_question(&mut h);
        // Observe insertion, so even a shell that exits before the next poll counts.
        let jobs = h.core().services().jobs.clone();
        assert!(jobs.available());
        let launched = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&launched);
        let observer: Arc<ned_proc::jobs::JobObserver> = Arc::new(move |id| {
            if jobs.info(id).is_some_and(|job| job.pty) {
                seen.store(true, Ordering::SeqCst);
            }
        });
        h.core().services().jobs.observe(&observer);
        h.keys("<f6>");
        h.wait_for(|h| h.core().activity().gate_open, PROCESS_LIMIT)
            .expect("the shell prompt opened");
        h.type_text("echo launched").keys("RET");
        let terminal = h.update(|cx| {
            let ed = cx.editor();
            assert_eq!(ed.prompts.len(), 1);
            assert_eq!(innermost(ed, first), Some(question));
            ed.buffers
                .by_name("held/async")
                .expect("a terminal reserved for the shell")
        });
        h.interrupt();
        assert!(
            h.update(|cx| cx.editor().buffers.get(terminal).is_none()),
            "quit released the terminal"
        );
        answer_visit(&mut h, first, question, answer);
        assert_eq!(int(&mut h, "return #ned.project.info().untrusted"), untrusted);
        assert!(
            !launched.load(Ordering::SeqCst),
            "{answer} started the cancelled shell"
        );
    }
}

fn with_disk_store(prepare: impl Fn(&mut StoreConfig) + Send + Sync + 'static) -> Harness {
    Harness::new(HarnessOpts {
        services: ServiceOverrides {
            store: Some(Arc::new(move |cx: &ServiceContext<'_>| {
                let mut config = StoreConfig {
                    dir: cx.dirs.state().to_path_buf(),
                    cpu: cx.cpu.clone(),
                    clock: Arc::clone(cx.clock),
                    rt: cx.rt.clone(),
                };
                prepare(&mut config);
                StoreService::open(config)
            })),
            ..ServiceOverrides::default()
        },
        ..HarnessOpts::default()
    })
    .expect("the harness starts")
}

#[test]
fn updating_a_document_before_store_loading_preserves_saved_fields() {
    let mut h = with_disk_store(|config| {
        let dir = &config.dir;
        fs::create_dir_all(dir.join("pkg/user")).expect("store directory");
        let saved = r#"{"format":"ned.lua_document","version":1,"lua_version":1,
            "writer_id":"1","session":"old","sequence":1,"value":{"a":1}}"#;
        for name in ["startup", "reload", "later"] {
            fs::write(dir.join(format!("pkg/user/{name}.json")), saved).expect("saved document");
        }
    });
    let report = unit::run_source(
        h.core(),
        "init.lua",
        br#"
        function change(name)
          local doc = ned.store.document(name)
          doc:update(function(t) t.b = 2 end)
          local v = doc:get()
          return v.a + v.b
        end
        assert(change("startup") == 3)
        "#,
        &UnitOptions::startup(),
    );
    assert!(report.ok(), "{:?}", report.lines());
    let report = unit::run_source(
        h.core(),
        "init.lua",
        br#"assert(change("reload") == 3)"#,
        &UnitOptions::reload(),
    );
    assert!(report.ok(), "{:?}", report.lines());
    process_task(&mut h, "sum = change('later')");
    assert_eq!(int(&mut h, "return sum"), 3);
}

#[test]
fn the_first_journal_read_replays_saved_records() {
    let mut h = with_disk_store(|config| {
        let dir = config.dir.join("pkg/user");
        fs::create_dir_all(&dir).expect("store directory");
        let saved = r#"{"format":"ned.lua_journal","version":1}
{"v":1,"r":7}
"#;
        for name in ["startup", "later"] {
            fs::write(dir.join(format!("{name}.jsonl")), saved).expect("saved journal");
        }
    });
    let report = unit::run_source(
        h.core(),
        "init.lua",
        br#"
        function history(name)
          return ned.store.journal(name, { replay = function(s, r) s.last = r end })
        end
        assert(history("startup"):records()[1] == 7)
        "#,
        &UnitOptions::startup(),
    );
    assert!(report.ok(), "{:?}", report.lines());
    process_task(&mut h, "last = history('later'):state().last");
    assert_eq!(int(&mut h, "return last"), 7);
}

#[test]
fn reloading_a_configuration_does_not_wait_for_a_journal_lock() {
    let mut h = with_disk_store(|config| {
        fs::create_dir_all(config.dir.join("pkg/user")).expect("store directory");
    });
    let before = unit::run_source(
        h.core(),
        "init.lua",
        br#"ned.keymap.set("global", "<f6>", "move.buffer_start")"#,
        &UnitOptions::startup(),
    );
    assert!(before.ok(), "{:?}", before.lines());
    let dirs = h.isolation().dirs();
    fs::create_dir_all(dirs.config()).expect("configuration directory");
    fs::write(
        dirs.config().join("init.lua"),
        br#"
        ned.store.journal("locked"):records()
        ned.keymap.set("global", "<f6>", "move.buffer_end")
        "#,
    )
    .expect("new configuration");
    let file = dirs.state().join("pkg/user/locked.jsonl");
    let holder = ned_platform::fs::ops::open_append(&file, 0o600).expect("open journal");
    assert!(ned_platform::fs::ops::try_lock(&holder).expect("another writer"));
    let reports = h
        .run("reload", move |core| async move {
            let result = unit::reload(&core).await;
            drop(holder);
            result
        })
        .expect("reload finished")
        .expect("reloaded");
    let report = reports.first().expect("init.lua");
    assert!(report.ok(), "{:?}", report.lines());
    assert!(report.elapsed < unit::UNIT_TIMEOUT);
    assert_eq!(
        string(&mut h, "return ned.keymap.lookup('<f6>').cmd"),
        "move.buffer_end"
    );
}

fn single_worker_store() -> (Harness, ned_base::CpuPool) {
    use ned_base::{CpuPool, PoolConfig};

    let cpu = CpuPool::new(PoolConfig {
        cpu_permits: 1,
        io_workers: 1,
    });
    let store_cpu = cpu.clone();
    (with_disk_store(move |config| config.cpu = store_cpu.clone()), cpu)
}

/// The harness waits for the store writer, so release it from Lua before returning.
fn with_held_store(test: impl FnOnce(&mut Harness)) {
    let (mut h, cpu) = single_worker_store();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let worker = cpu.run(ned_base::Prio::Io, CancelToken::never(), move |_| {
        held.recv_timeout(PROCESS_LIMIT)
    });
    let vm = Vm::of(h.core()).expect("VM");
    let resume = vm
        .lua()
        .create_function(move |_, ()| release.send(()).map_err(mlua::Error::external))
        .expect("release function");
    vm.lua().globals().set("release_store", resume).expect("release");
    test(&mut h);
    h.services_runtime()
        .block_on(worker)
        .expect("worker")
        .expect("released");
}

#[test]
fn a_cold_journal_read_keeps_the_command_edit_open_for_rollback() {
    with_held_store(|h| {
        eval(
            h,
            r#"
            ned.command.define("test.rollback", {
              doc = "Fail after reading the journal.",
              run = function(cx)
                cx.buffer:delete(0, 3)
                ned.store.journal("slow"):records()
                release_store()
                error("stop")
              end,
            })
            ned.keymap.set("global", "<f6>", "test.rollback")
            "#,
        );
        h.type_text("keep").keys("<f6>");
        assert_eq!(h.buffer("scratch"), "keep");
    });
}

#[test]
fn compaction_can_read_a_cold_journal_in_a_task() {
    with_held_store(|h| {
        process_task(
            h,
            r#"
            local other = ned.store.journal("other")
            local log = ned.store.journal("log", { compact_every = 1, replay = function(s, n)
              other:records()
              s.sum = (s.sum or 0) + n
            end })
            log:append(1)
            accepted = pcall(log.append, log, 2)
            release_store()
            sum = log:state().sum
            "#,
        );
        eval(h, "assert(accepted and sum == 3)");
    });
}

#[test]
fn quit_during_a_first_document_read_prevents_the_update_callback() {
    use ned_base::Prio;

    let (mut h, cpu) = single_worker_store();
    eval(
        &mut h,
        r#"
        ned.command.define("test.read_prefs", {
          doc = "Update saved preferences.",
          run = function()
            local doc = ned.store.document("slow")
            local ok, err = pcall(doc.update, doc, function(t) ran = true t.a = 1 end)
            stopped = not ok and err.kind == "cancelled"
          end,
        })
        ned.keymap.set("global", "<f6>", "test.read_prefs")
        "#,
    );
    let (release, held) = std::sync::mpsc::channel::<()>();
    let worker = cpu.run(Prio::Io, CancelToken::never(), move |_| {
        let _ = held.recv();
    });
    h.keys("<f6>").advance(Duration::from_millis(250));
    h.update(|cx| assert!(cx.gate().open() && !cx.gate().is_idle()));
    h.interrupt();
    eval(&mut h, "assert(stopped and not ran)");
    drop(release);
    h.services_runtime().block_on(worker).expect("released");
    h.settle();
    eval(&mut h, "assert(not ran)");
}

#[test]
fn an_accepted_document_write_is_never_silently_ignored() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        local prefs = ned.store.document("prefs")
        local newer = ned.store.document("prefs", { version = 2 })
        prefs:set("before")
        prefs:update(function()
          newer:set("intervening")
          return "after"
        end)
        assert(prefs:get() == "after")
        newer:set("newer")
        local ok, err = pcall(prefs.set, prefs, "older")
        assert(not ok and err.kind == "read_only")
        assert(newer:get() == "newer")
        "#,
    );
}

#[test]
fn a_reload_under_way_refuses_a_second_one() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        ned.spawn(function() first = #ned.config.reload() end)
        ned.spawn(function() second = tostring(select(2, pcall(ned.config.reload))) end)
        "#,
    );
    h.settle();
    assert_eq!(int(&mut h, "return first"), 0, "no startup file to run again");
    let second = string(&mut h, "return second");
    assert!(second.contains("being reloaded already"), "{second}");
    eval(
        &mut h,
        r#"
        ned.spawn(function()
          ned.config.eval("inside = tostring(select(2, pcall(ned.config.reload)))", { name = "nested" })
        end)
        "#,
    );
    h.settle();
    let inside = string(&mut h, "return inside");
    assert!(
        inside.contains("outside a task"),
        "a unit cannot reload the configuration it belongs to (its chunk is no task): {inside}"
    );
}

#[test]
fn a_reloaded_init_lua_has_no_startup_io() {
    let mut h = harness();
    let config = h.isolation().dirs().config().to_path_buf();
    fs::create_dir_all(&config).expect("the configuration directory");
    fs::write(
        config.join("init.lua"),
        "reload_io = tostring(select(2, pcall(io.open, '/etc/hostname')))",
    )
    .expect("init.lua");
    eval(
        &mut h,
        "ned.spawn(function() reloaded = ned.config.reload()[1].status end)",
    );
    h.settle();
    assert_eq!(string(&mut h, "return reloaded"), "ok");
    let io = string(&mut h, "return reload_io");
    assert!(io.contains("only while startup files load"), "{io}");
}

fn tests_config() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/config")
}

#[test]
fn the_ported_configuration_loads_and_the_verbatim_ports_compile() {
    let mut h = harness();
    let config = tests_config();
    let reports = h
        .run("ports", move |core| async move {
            unit::run_startup(&core, &config).await
        })
        .expect("the startup files ran");
    let names: Vec<&str> = reports.iter().map(|r| &*r.name).collect();
    assert_eq!(names, ["settings.toml", "init.lua"]);
    for report in &reports {
        assert!(report.ok(), "{:?}", report.lines());
    }
    assert_eq!(
        string(&mut h, "return ned.theme.current()"),
        "dusk",
        "the user's theme from themes/"
    );
    let early = h.update(|cx| unit::early_options(cx.editor()));
    assert!(
        early
            .iter()
            .any(|(name, value)| &**name == "ui.theme" && matches!(value, Value::Str(s) if &**s == "dusk")),
        "the early options hold the theme: {early:?}"
    );
    assert_eq!(
        string(&mut h, "return ned.keymap.lookup('C-c d').cmd"),
        "user.insert_date"
    );
    assert!(matches!(
        eval(&mut h, "return ned.opt.user.announce_saves"),
        Value::Bool(true)
    ));
    let vm = Vm::of(h.core()).expect("the editor has a VM");
    for port in ["init.lua", "lua/user/keys.lua"] {
        let source = fs::read(tests_config().join("ned").join(port)).expect("the verbatim port");
        vm.lua()
            .load(&source)
            .set_name(port)
            .into_function()
            .unwrap_or_else(|err| panic!("{port} does not compile: {err}"));
    }
}

fn startup_with_settings(h: &mut Harness, settings: &str, init: &str) -> Vec<unit::UnitReport> {
    let config = h.isolation().dirs().config().to_path_buf();
    fs::create_dir_all(&config).expect("the configuration directory");
    fs::write(config.join("settings.toml"), settings).expect("settings.toml");
    fs::write(config.join("init.lua"), init).expect("init.lua");
    h.run("startup", move |core| async move {
        unit::run_startup(&core, &config).await
    })
    .expect("startup")
}

#[test]
fn an_unknown_mode_in_the_settings_is_reported_with_its_line() {
    let mut h = harness();
    let settings = "[buffers]\nquit_buries_modes = [\"text\", \"prog\"]\n";
    let mut reports = startup_with_settings(&mut h, settings, "");
    let reports = h
        .run("finish", move |core| async move {
            core.update(|cx| unit::defer_keymap_checks(cx.editor()))
                .expect("defer");
            unit::finish_startup_keymaps(&core, &mut reports).await;
            reports
        })
        .expect("the names are looked up");
    let warnings: Vec<String> = reports[0]
        .diagnostics
        .iter()
        .map(|d| format!("{}: {}", d.place, d.message))
        .collect();
    assert_eq!(warnings, ["settings.toml:2:1: unknown mode prog"]);
}

#[test]
fn startup_rejects_a_nonregular_module() {
    if !ned_platform::test_tools::unix_only("a device that reads as an empty file") {
        return;
    }
    let mut h = harness();
    let reports = startup_with_settings(&mut h, "", "package.path = '/dev/null'\nrequire('device')");
    let error = reports
        .last()
        .expect("init.lua")
        .outcome
        .error()
        .expect("load failed");
    assert!(
        error.contains("/dev/null") && error.contains("not a regular file"),
        "{error}"
    );
}

#[test]
fn startup_searches_past_a_directory_for_its_init_module() {
    let mut h = harness();
    let dir = h.isolation().dirs().config().join("mods/foo");
    fs::create_dir_all(&dir).expect("module folder");
    fs::write(dir.join("init.lua"), "return 42").expect("module");
    let reports = startup_with_settings(
        &mut h,
        "",
        "local root = ned.dirs.config .. '/mods/?'\npackage.path = root .. ';' .. root .. '/init.lua'\n\
         assert(require('foo') == 42)",
    );
    let init = reports.last().expect("init.lua");
    assert!(init.ok(), "{:?}", init.lines());
}

#[test]
fn the_config_directory_is_literal_at_startup_in_tasks_and_on_reload() {
    let mut h = harness();
    let dir = if ned_platform::RUNNING_ON_WINDOWS {
        "a;b"
    } else {
        "a;?b"
    };
    let dirs = ned_platform::dirs::Dirs::under(&h.path(dir), "ned").expect("private directories");
    let config = dirs.config().to_path_buf();
    h.update(|cx| cx.editor().ext.insert(dirs));
    let lua = config.join("lua");
    fs::create_dir_all(lua.join("tree")).expect("module folder");
    fs::write(config.join("init.lua"), "flat = require('flat')").expect("init.lua");
    fs::write(lua.join("flat.lua"), "return 42").expect("flat module");
    fs::write(lua.join("tree/init.lua"), "return 43").expect("nested module");
    let reports = h
        .run("startup", move |core| async move {
            unit::run_startup(&core, &config).await
        })
        .expect("startup");
    assert!(reports[0].ok(), "{:?}", reports[0].lines());
    assert_eq!(int(&mut h, "return flat"), 42);
    task(&mut h, "nested = require('tree')");
    assert_eq!(int(&mut h, "return nested"), 43);
    fs::write(lua.join("flat.lua"), "return 44").expect("new source");
    task(&mut h, "ned.config.reload()");
    assert_eq!(int(&mut h, "return flat"), 44);
}

#[test]
fn reload_drops_task_modules_under_a_non_unicode_config_directory() {
    use ned_platform::test_tools::{invalid_name_encoding, not_unicode};

    let mut h = harness();
    let root = h.path("").join(not_unicode("config-", ""));
    let dirs = ned_platform::dirs::Dirs::under(&root, "ned").expect("private directories");
    let config = dirs.config().to_path_buf();
    let lua = config.join("lua");
    match fs::create_dir_all(&lua) {
        Err(err) if invalid_name_encoding(&err) => return,
        result => result.expect("module folder"),
    }
    h.update(|cx| cx.editor().ext.insert(dirs));
    h.run("startup", move |core| async move {
        unit::run_startup(&core, &config).await
    })
    .expect("startup");
    let file = lua.join("outside.lua");
    fs::write(&file, "return 1").expect("module");
    task(&mut h, "outside = require('outside')");
    assert_eq!(int(&mut h, "return outside"), 1);
    for n in [2, 3] {
        fs::write(&file, format!("return {n}")).expect("new source");
        task(&mut h, "ned.config.reload()");
        assert_eq!(int(&mut h, "return (require('outside'))"), n);
    }
}

fn unreadable_scheme(h: &Harness, name: &str) -> PathBuf {
    let keys = h.isolation().dirs().config().join("keys");
    fs::create_dir_all(&keys).expect("keys");
    let file = keys.join(format!("{name}.lua"));
    fs::write(&file, [0xff]).expect("personal scheme");
    file
}

fn start_scheme(h: &mut Harness, name: &str) -> Vec<unit::UnitReport> {
    startup_with_settings(h, &format!("[keys]\nscheme = '{name}'\n"), "");
    h.run("scheme", |core| async move {
        core.update(|cx| unit::defer_keymap_checks(cx.editor()))
            .expect("defer");
        let mut reports = unit::run_scheme(&core, true);
        unit::finish_startup_keymaps(&core, &mut reports).await;
        reports
    })
    .expect("scheme ran")
}

/// Startup chooses the first scheme.
fn before_startup() -> Harness {
    Harness::new(HarnessOpts {
        area_keys: false,
        ..HarnessOpts::default()
    })
    .expect("the harness starts")
}

fn active_scheme(h: &mut Harness) -> String {
    string(h, "return require('ned.layouts').active()")
}

#[test]
fn an_unreadable_emacs_scheme_fails_before_the_shipped_one_runs() {
    let mut h = before_startup();
    unreadable_scheme(&h, "emacs");
    let reports = start_scheme(&mut h, "emacs");
    let error = reports[0].outcome.error().expect("personal scheme failed");
    assert!(
        error.contains("keys/emacs.lua") && error.contains("UTF-8"),
        "{error}"
    );
    assert!(reports[1].ok(), "{:?}", reports[1].lines());
}

#[test]
fn an_unreadable_initial_scheme_does_not_fail_a_different_final_choice() {
    let mut h = before_startup();
    let config = h.isolation().dirs().config().to_owned();
    unreadable_scheme(&h, "emacs");
    fs::write(config.join("init.lua"), "ned.opt.keys.scheme = 'ned-adv360'").expect("init.lua");
    let reports = h
        .run("startup", move |core| async move {
            unit::run_settings(&core, &config).await;
            core.update(|cx| unit::defer_keymap_checks(cx.editor()))
                .expect("defer");
            let mut reports = unit::run_scheme(&core, true);
            reports.extend(unit::run_init(&core, &config, &UnitOptions::startup()).await);
            unit::finish_startup_keymaps(&core, &mut reports).await;
            reports
        })
        .expect("startup");
    assert_eq!(active_scheme(&mut h), "ned-adv360");
    assert!(reports.iter().all(unit::UnitReport::ok), "{reports:?}");
    let log = h.buffer("Messages");
    assert!(
        log.contains("keys/emacs.lua") && !log.contains("Initialization failed"),
        "{log}"
    );
}

#[test]
fn switching_to_a_repaired_scheme_reads_it_again() {
    let mut h = before_startup();
    let mine = unreadable_scheme(&h, "mine");
    start_scheme(&mut h, "emacs");
    fs::write(mine, "return {}").expect("repaired scheme");
    eval(&mut h, "ned.opt.keys.scheme = 'mine'");
    h.settle();
    assert_eq!(active_scheme(&mut h), "mine");
}

#[test]
fn repairing_a_parent_restores_the_requested_scheme_after_fallback() {
    let mut h = before_startup();
    let keys = h.isolation().dirs().config().join("keys");
    let parent = unreadable_scheme(&h, "ned-adv360");
    fs::write(keys.join("mine.lua"), "return { inherits = 'ned-adv360' }").expect("scheme");
    start_scheme(&mut h, "mine");
    assert_eq!(active_scheme(&mut h), "emacs");
    fs::write(keys.join("emacs.lua"), "return {}").expect("edit the fallback");
    task(&mut h, "ned.config.reload()");
    assert_eq!(active_scheme(&mut h), "emacs");
    fs::write(parent, "return {}").expect("repaired parent");
    task(&mut h, "ned.config.reload()");
    assert_eq!(active_scheme(&mut h), "mine");
}

#[test]
fn saved_lua_options_are_ready_on_definition_and_lua_can_override_them() {
    let mut h = harness();
    let reports = startup_with_settings(
        &mut h,
        "[user]\nflag = true\nother = true\n",
        r#"
        ned.option.define {
          name = "user.flag", type = ned.t.bool, default = false, persist = true, doc = "A flag.",
          apply = function(new, old) applied = new and not old end,
        }
        assert(ned.opt.user.flag and applied)
        ned.option.define { name = "user.other", type = ned.t.bool, default = false, doc = "Another." }
        assert(ned.opt.user.other)
        ned.opt.user.other = false
        "#,
    );
    for report in &reports {
        assert!(
            report.ok() && report.diagnostics.is_empty(),
            "{:?}",
            report.lines()
        );
    }
    assert!(!h.buffer("Messages").contains("unknown option `user."));
    assert_eq!(eval(&mut h, "return ned.opt.user.other"), Value::Bool(false));
    assert_eq!(
        string(&mut h, "return ned.option.info('user.other').source.kind"),
        "unit"
    );
    assert_eq!(
        string(&mut h, "return ned.option.info('user.flag').source.location"),
        "settings.toml:2:1"
    );
    task(&mut h, "reloaded = ned.config.reload()[1].status");
    assert_eq!(string(&mut h, "return reloaded"), "ok");
    assert_eq!(eval(&mut h, "return ned.opt.user.flag"), Value::Bool(true));
}

#[test]
fn rolling_back_repeated_and_interleaved_unit_writes_restores_the_live_setting() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        for _,v in ipairs {"a","b","c"} do ned.history.add("stack", v) end
        local function write_stack(name, n)
            local src = n and ("ned.env.set('LUA_STACK','"..n.."') ned.history.define('stack',{max="..n.."})") or ""
            ned.config.eval(src .. " " .. src, {name = name})
        end
        write_stack("A",1)
        write_stack("B",2)
        write_stack("B")
        assert(ned.env.get("LUA_STACK") == "1")
        assert(#ned.history.get("stack") == 1)
        write_stack("B",2)
        write_stack("C",3)
        write_stack("B")
        write_stack("C")
        assert(ned.env.get("LUA_STACK") == "1")
        assert(#ned.history.get("stack") == 1)
        write_stack("C",3)
        ned.history.add("stack", "d")
        write_stack("A")
        assert(ned.env.get("LUA_STACK") == "3")
        assert(#ned.history.get("stack") == 3)
        write_stack("C")
        assert(ned.env.get("LUA_STACK") == nil)
        assert(#ned.history.get("stack") == 4)
    "#,
    );
}

#[test]
fn rolling_back_a_unit_keeps_later_session_environment_writes() {
    let mut h = harness();
    eval(
        &mut h,
        "ned.config.eval([[ned.env.set('LUA_SESSION','same')]], {name='a'})",
    );
    // Accept the existing value. Comparing values alone would miss this session write.
    h.keys("M-x env.set RET").type_text("LUA_SESSION").keys("RET RET");
    eval(
        &mut h,
        "ned.config.eval([[ned.env.unset('LUA_SESSION')]], {name='b'})",
    );
    eval(
        &mut h,
        "ned.config.eval('', {name='b'}) ned.config.eval('', {name='a'})",
    );
    assert_eq!(string(&mut h, "return ned.env.get('LUA_SESSION')"), "same");
    eval(
        &mut h,
        "ned.config.eval([[ned.env.set('LUA_SESSION','new')]], {name='c'})",
    );
    h.keys("M-x env.unset RET").type_text("LUA_SESSION").keys("RET");
    eval(
        &mut h,
        "assert(ned.env.get('LUA_SESSION') == nil) ned.config.eval('', {name='c'}) assert(ned.env.get('LUA_SESSION') == nil)",
    );
}

#[test]
fn stores_never_discard_keys_outside_a_list() {
    eval(
        &mut harness(),
        r#"
        local doc = ned.store.document("shapes")
        doc:set({"kept"})
        assert(not pcall(doc.set, doc, {"a", "b", version = 2}))
        assert(not pcall(doc.set, doc, {lines = {[1] = "x", [40] = "y"}}))
        assert(not pcall(doc.update, doc, function(t) t.version = 2 end))
        assert(doc:get()[1] == "kept")
        local j = ned.store.journal("shapes-log", {compact_every = 1, replay = function(s, r)
          s[#s + 1] = r
          s.count = #s
        end})
        assert(not pcall(j.append, j, {1, version = 2}))
        j:append("one")
        assert(not pcall(j.append, j, "two"))
        assert(#j:records() == 2 and j:state().count == 2)
        "#,
    );
}

#[test]
fn journal_replays_mixed_state_records_across_compaction() {
    eval(
        &mut harness(),
        r#"
        local j = ned.store.journal("mixed", {compact_every = 2, replay = function(s,r)
            s.sum = (s.sum or 0) + r.n
        end})
        j:append({n=2})
        j:append({["$state"]={}, n=3})
        assert(#j:records()==2 and j:state().sum==5)
        j:append({n=4})
        assert(#j:records()==0 and j:state().sum==9)
    "#,
    );
}

#[test]
fn cancelled_before_first_resume_has_no_effects() {
    let mut h = harness();
    eval(
        &mut h,
        r#"
        local function fire() started=true end
        stopped = ned.spawn(fire)
        stopped:cancel()
        timer = ned.timer.after(0,fire)
        timer:stop()
        ned.config.eval([[ned.spawn(function() rolled=true end)
            ned.timer.after(0,function() rolled=true end)]],{name="tasks"})
        ned.config.eval("",{name="tasks"})
    "#,
    );
    h.settle();
    eval(
        &mut h,
        "assert(stopped.done and not started and not rolled and not timer.active)",
    );
    if !ned_platform::RUNNING_ON_WINDOWS {
        eval(&mut h, "assert(not pcall(ned.timer.after,9.3e21,function() end))");
    }
}

#[test]
fn saved_macro_with_a_bad_key_keeps_its_command_and_the_following_definition() {
    let mut h = harness();
    let report = unit::run_source(
        h.core(),
        "macros.lua",
        br#"
        ned.macro.define("badkey","a",{key="<invalid>"})
        ned.macro.define("next","b")
    "#,
        &UnitOptions::startup(),
    );
    assert!(report.ok(), "{:?}", report.lines());
    h.settle();
    h.keys("M-x macro.badkey RET M-x macro.next RET");
    assert_eq!(h.buffer("scratch"), "ab");
}

#[test]
fn removing_an_overlapping_key_batch_leaves_no_binding() {
    eval(
        &mut harness(),
        r#"
        local k = ned.keymap
        local p = k.define("shared")
        k.define("outer")
        k.set("outer","a",p)
        k.set("outer","b",p)
        local rows = {["a x"]="buffer.switch",["b x"]="keyboard.quit_dwim"}
        local h = k.set_many("outer",rows)
        assert(k.get("shared","x") == "keyboard.quit_dwim")
        h:remove()
        assert(k.get("shared","x")==nil)
        h=k.set_maps({outer=rows})
        k.set_maps({},h)
        assert(k.get("shared","x")==nil)
        rows["z <bad-key>"]="keyboard.quit_dwim"
        assert(not pcall(k.set_many,"outer",rows))
        assert(k.get("shared","x")==nil)
        assert(not pcall(k.set_maps,{outer=rows}))
        assert(k.get("shared","x")==nil)
    "#,
    );
}

#[test]
fn failed_restoration_does_not_leave_an_orphan_binding() {
    eval(
        &mut harness(),
        r#"
        local k=ned.keymap
        k.define("restore")
        local old={restore={a="buffer.switch",["z x"]="keyboard.quit_dwim"}}
        local h=k.set_maps(old)
        local blocker=k.set("restore","z","buffer.switch")
        -- Both batches must reach binding, where z is no longer a prefix.
        local ok,err=pcall(k.set_maps,{restore={["z y"]="buffer.switch"}},h)
        assert(not ok and tostring(err):find("restoring previous bindings failed",1,true), tostring(err))
        assert(k.get("restore","a")==nil)
        blocker:remove()
        k.set_maps(old,h):remove()
        assert(k.get("restore","a")==nil)
    "#,
    );
}

#[test]
fn initial_state_checks_the_entire_table_before_installing_any_entry() {
    eval(
        &mut harness(),
        r#"
        ned.mode.define_major("one",{})
        ned.mode.define_major("two",{})
        local states={one="normal",two="normal"}
        local first=next(states)
        ned.mode.set(first)
        local before=ned.modal.current()
        states[first]=before=="normal" and "insert" or "normal"
        -- An unknown name can be defined later. A table is never a state name.
        states[next(states,first)]={}
        assert(not pcall(ned.modal.initial_state,states))
        ned.mode.set("plain")
        ned.mode.set(first)
        assert(ned.modal.current()==before)
    "#,
    );
}

#[test]
fn overlapping_section_renders_keep_the_latest_contents_and_field_offset() {
    use ned_core::list::{editable, provider};
    let mut h = harness();
    eval(
        &mut h,
        r#"
        ned.list.define("names",{editable={policy="commit",commit=function() end}})
        names=ned.list.create{name="names",mode="names"}
        function render(name)
            ned.section.render(names,function(w)
                w:section("group","fruit",function(w)
                    w:heading("Fruit")
                    w:item("name: "..name,{field=6,data=name})
                end)
            end)
        end
        render("pear")
        ned.list.show(names,"here")
    "#,
    );
    let buf = Vm::of(h.core())
        .expect("VM")
        .lua()
        .globals()
        .get::<mlua::AnyUserData>("names")
        .expect("names")
        .borrow::<ned_lua::api::buffer::Buffer>()
        .expect("list")
        .id();
    h.run("overlapping renders", move |core| async move {
        let vm = Vm::of(&core).expect("vm");
        let render = |name: &str| {
            vm.eval(&core, "render.lua", name).expect("render");
            core.read(|r| provider::current(r.editor(), buf))
                .expect("generation")
        };
        let old = render("render('kiwi')");
        let latest = render("render('apple')");
        assert_ne!(old, latest);
    })
    .expect("renders");
    h.wait_for(|h| h.buffer("names") == "Fruit\nname: apple\n", PROCESS_LIMIT)
        .expect("last render");
    h.run(
        "edit",
        move |core| async move { editable::start(&core, buf).await },
    )
    .expect("start")
    .expect("edit");
    let fields = h.update(move |cx| editable::field_ranges(cx.editor(), buf));
    assert_eq!(fields, vec![12..17]);
    eval(&mut h, "assert(ned.list.items(names):at(12).data=='apple')");
    eval(&mut h, "assert(names.items:at({line=2, col=6}).data=='apple')");
}

#[test]
fn refused_lists_create_no_buffers_and_keep_existing_results() {
    eval(
        &mut harness(),
        r#"
        ned.mode.define_minor("extra",{})
        assert(not pcall(ned.list.create,{name="leftover",mode="extra"}))
        assert(ned.buffer.get("leftover")==nil)
        local spec={title="results",items={},display="invalid"}
        assert(not pcall(ned.locus.show,spec))
        assert(ned.buffer.get("results")==nil)
        local list=ned.locus.show{title="results",items={{file="a",line=2,text="match"}}}
        local before=list:text()
        assert(not pcall(ned.locus.show,spec))
        assert(#before>0 and list:text()==before)
    "#,
    );
}

#[test]
fn bad_option_scopes_and_groups_cannot_change_unrelated_options() {
    eval(
        &mut harness(),
        r#"
        local name="editing.tab_width"
        local old=ned.option.get(name,"global")
        local b=ned.buffer.current()
        assert(not pcall(ned.option.set,name,2,{bufffer=b}))
        assert(not pcall(ned.option.set,name,2,{buffer=b,mode="plain"}))
        assert(not pcall(ned.option.set,name,2,{scope="buffer"}))
        assert(not pcall(ned.option.set,name,2,{scope="global",buffer=b}))
        assert(not pcall(ned.option.set,name,2,{scope="bufffer",buffer=b}))
        assert(not pcall(ned.option.set,name,2,{scope="project",project=".",mode="plain"}))
        local wrong = {kind="view",id=ned.frame.current().id}
        assert(not pcall(ned.option.get,name,{scope="frame",frame=wrong}))
        assert(ned.option.get(name,"global")==old)
        ned.option.get(name,{project=".",mode="plain"})
        assert(not pcall(ned.opt.set,{unknown_group={}}))
        local cycle={}
        cycle.editing=cycle
        assert(not pcall(ned.opt.set_atomic,cycle))
        local empty={}
        ned.opt.set{editing=empty,perf=empty}
    "#,
    );
}

#[test]
fn job_exit_sees_the_complete_buffer_on_both_streams() {
    let mut h = processes();
    eval(
        &mut h,
        r#"
        local out=ned.buffer.current()
        local err=ned.buffer.create{name="errors"}
        ned.job.spawn{
            cmd={"sh","-c","head -c 524288 /dev/zero | tr '\\000' x; head -c 524288 /dev/zero | tr '\\000' y >&2"},
            stdout=out, stderr=err,
            on_exit=function() total=out:len()+err:len() end,
        }
    "#,
    );
    h.wait_for(
        |h| matches!(peek(h, "return total"), Value::Int(_)),
        PROCESS_LIMIT,
    )
    .expect("exit");
    assert_eq!(int(&mut h, "return total"), 1048576);
}

#[test]
fn current_lookups_use_the_parked_frame_and_allow_a_frameless_server() {
    let h = harness();
    h.core()
        .update(|cx| {
            let frame = cx.editor().focused_frame().expect("attached frame");
            assert!(ned_core::server::detach(cx, frame));
        })
        .expect("detach");
    peek(
        &h,
        "assert(ned.frame.current() and ned.view.current() and ned.buffer.current())",
    );
    h.core()
        .update(|cx| cx.editor().frames.clear())
        .expect("remove parked frame");
    peek(
        &h,
        r#"
        assert(ned.frame.current() == nil)
        assert(ned.tab.current() == nil)
        assert(ned.window.current() == nil)
        assert(ned.view.current() == nil)
        assert(ned.buffer.current() == nil)
        assert(ned.modeline.format() == nil)
    "#,
    );
}

#[test]
fn a_restore_tells_an_unreadable_session_from_a_missing_one() {
    fn session_file(state: &Path) -> PathBuf {
        state.join(ned_core::session::doc::DOC).with_extension("json")
    }
    let mut h = with_disk_store(|cfg| fs::create_dir_all(session_file(&cfg.dir)).expect("block the file"));
    let from_lua =
        "local ok, err = pcall(ned.session.restore) restored = ok kind = err.kind message = tostring(err)";

    process_task(&mut h, from_lua);
    assert!(matches!(eval(&mut h, "return restored"), Value::Bool(false)));
    let message = string(&mut h, "return message");
    assert!(message.contains("Cannot read session"), "{message}");
    assert_eq!(string(&mut h, "return kind"), "user");
    h.keys("M-x session.restore RET");
    h.wait_for(
        |h| h.echo().is_some_and(|e| e.contains("session:")),
        PROCESS_LIMIT,
    )
    .expect("the command answers");
    let echo = h.echo().expect("an error");
    assert!(echo.contains("Cannot read session"), "{echo}");
    assert!(!h.buffer("Messages").contains("No session to restore"));

    let state = h.core().read(|r| {
        r.editor()
            .ext
            .get::<ned_platform::dirs::Dirs>()
            .map(|dirs| dirs.state().to_path_buf())
    });
    let file = session_file(&state.expect("free").expect("the editor's directories"));
    fs::remove_dir(&file).expect("unblock the file");
    h.keys("M-x session.restore RET");
    h.wait_for(
        |h| h.echo().is_some_and(|e| e.contains("No session to restore")),
        PROCESS_LIMIT,
    )
    .expect("the file is missing");
    process_task(&mut h, from_lua);
    let message = string(&mut h, "return message");
    assert!(message.contains("no session to restore"), "{message}");
    assert_eq!(string(&mut h, "return kind"), "not_found");
}
