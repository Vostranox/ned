// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Audit the GUI core from `startup.done`, including store loading and exit flushes.
//! Run each workload in a separate process so the Perl lookup is uncached.
//! File, network, process and sync syscalls must stay off the core thread.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use ned_app::runtime::{StartupInfo, StartupPlan};
use ned_base::InputSeq;
use ned_platform::audit::{self, Audit};
use ned_platform::test_tools::set_mode;
use support::Private;
use support::core::{CoreUi, WAIT, buffer_text, echo_text, real_services, wait_for_file};

const INIT_LUA: &str = r#"
ned.command.define("audit-insert", { doc = "Insert a word from Lua.", run = function(cx) cx.buffer:insert("lua ") end })
ned.keymap.set("global", "C-c i", "audit-insert")
ned.command.define("audit-sleep", { doc = "Sleep, then insert.", run = function(cx)
  ned.sleep(20)
  cx.buffer:insert("slept ")
end })
ned.keymap.set("global", "<f6>", "audit-sleep")
ned.command.define("audit-spawn", { doc = "Spawn a sleeping task.", run = function()
  ned.spawn(function() ned.sleep(5); ned.message("spawned task done") end)
end })
ned.keymap.set("global", "<f7>", "audit-spawn")
ned.command.define("audit-spin", { doc = "Spin until C-g.", run = function()
  ned.lua.test_signal()
  while true do end
end })
ned.keymap.set("global", "<f5>", "audit-spin")
ned.on("buffer.changed", function() changes = (changes or 0) + 1 end)
"#;

#[test]
#[ignore = "installs a seccomp filter on the core thread; run by `cargo xtask syscall-audit`"]
fn the_core_thread_touches_no_file_network_or_process_after_startup() {
    let private = Private::new("audit").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    private.init_lua(INIT_LUA).expect("init.lua is written");
    let a = private.file("a.txt", "alpha\n").expect("a fixture");
    private.file("b.txt", "beta\n").expect("a fixture");
    let (mut editor, audit) = audited(&private, a.clone());

    let seq = editor.type_text("hello ");
    editor.wait_text(seq, "a.txt", |t| t == "hello alpha\n");
    let seq = editor.keys("C-x C-s");
    wait_for_file(&a, |t| t == "hello alpha\n");
    editor.wait_echo(seq, "Wrote");

    let seq = editor.keys("C-c i");
    editor.wait_text(seq, "a.txt", |t| t.starts_with("hello lua "));
    let seq = editor.keys("<f6>");
    editor.wait_text(seq, "a.txt", |t| t.starts_with("hello lua slept "));
    let seq = editor.keys("<f7>");
    editor.wait_echo(seq, "spawned task done");

    editor.keys("C-x C-f");
    editor.type_text("b.txt");
    let seq = editor.keys("RET");
    editor.wait_text(seq, "b.txt", |t| t == "beta\n");
    let seq = editor.type_text("x");
    editor.wait_text(seq, "b.txt", |t| t == "xbeta\n");
    let seq = editor.keys("C-/");
    editor.wait_text(seq, "b.txt", |t| t == "beta\n");

    editor.keys("M-x");
    editor.type_text("audit-insert");
    let seq = editor.keys("RET");
    editor.wait_text(seq, "b.txt", |t| t == "lua beta\n");

    let signals = ned_lua::api::lua::test_signals();
    editor.keys("<f5>");
    until_signalled(signals);
    let seq = editor.keys("C-g");
    editor.wait(|s| s.input_seq >= seq && s.status.interrupt.is_some());

    // Each modified file gets its own save prompt.
    let mut seq = editor.keys("C-x C-c");
    for _ in ["a.txt", "b.txt"] {
        editor.wait_echo(seq, "Save file ");
        seq = editor.keys("n");
    }
    editor.wait_echo(seq, "exit anyway?");
    editor.keys("y");
    editor.finish();
    assert_quiet(&audit);
}

/// The test guard prevents changes to the login item.
#[test]
#[ignore = "installs a seccomp filter on the core thread; run by `cargo xtask syscall-audit`"]
fn the_core_thread_looks_for_no_program_itself() {
    ned_platform::dirs::arm_test_guard();
    let private = Private::new("audit-programs").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let bin = programs(&private, &[("sudo", REFUSING_SUDO)]);
    private
        .init_lua(&format!(
            r#"
ned.env.path_prepend({:?})
ned.opt.files.root_helper = "sudo"
ned.command.define("audit-login-item", {{ doc = "Turn the login item on.", run = function()
  ned.opt.server.autostart = true
end }})
"#,
            bin.to_str().expect("a UTF-8 path")
        ))
        .expect("init.lua is written");
    let git = support::fixture_git(&private.project())
        .args(["init", "--quiet"])
        .status()
        .expect("git runs");
    assert!(git.success(), "git init: {git}");
    assert!(
        private.project().join(".git/HEAD").is_file(),
        "git initialized the fixture"
    );
    let a = private.file("a.txt", "alpha\n").expect("a fixture");
    let locked = private.file("locked.txt", "locked\n").expect("a fixture");
    set_mode(&locked, 0).expect("a file nobody may read");
    let (mut editor, audit) = audited(&private, a);

    let run = |editor: &mut CoreUi, command: &str, answers: &[&str]| {
        editor.keys("M-x");
        editor.type_text(command);
        let seq = editor.keys("RET");
        editor.wait_for(command, |s| {
            s.input_seq >= seq && answers.iter().any(|answer| echo_text(s).contains(answer))
        });
    };
    run(
        &mut editor,
        "audit-login-item",
        &["Cannot enable ned's login item"],
    );
    run(&mut editor, "server.unlink_cli", &["No link to this ned"]);
    // The second answer comes from a machine that has git-absorb.
    let absorb = [
        "needs the git-absorb executable",
        "no changes that could be absorbed",
    ];
    run(&mut editor, "git.commit_absorb", &absorb);

    let seq = open_as_root(&mut editor, &locked);
    editor.wait_echo(seq, "audit-read");
    editor.keys("M-x");
    editor.type_text("file.sudo_edit");
    editor.keys("RET");
    editor.type_text("x");
    let seq = editor.keys("C-x C-s");
    editor.wait_echo(seq, "audit-overwrite");
    exit_without_saving(editor);
    assert_quiet(&audit);
}

#[test]
#[ignore = "installs a seccomp filter on the core thread; run by `cargo xtask syscall-audit`"]
fn the_core_thread_leaves_the_files_of_a_root_helper_to_the_pool() {
    ned_platform::dirs::arm_test_guard();
    let private = Private::new("audit-root").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let osascript = "#!/bin/sh\necho runs > \"$0-runs\"\nexec sleep 60\n";
    let bin = programs(&private, &[("sudo", REFUSING_SUDO), ("osascript", osascript)]);
    let running = bin.join("osascript-runs");
    private
        .init_lua(&format!(
            r#"
ned.env.path_prepend({:?})
ned.opt.files.root_helper = "sudo"
ned.command.define("audit-osascript", {{ doc = "Use the staged files.", run = function()
  ned.opt.files.root_helper = "osascript"
end }})
"#,
            bin.to_str().expect("a UTF-8 path")
        ))
        .expect("init.lua is written");
    let locked = private.file("locked.txt", "locked\n").expect("a fixture");
    set_mode(&locked, 0).expect("a file nobody may read");
    let closed = private.project().join("closed");
    std::fs::create_dir(&closed).expect("a folder");
    let (mut editor, audit) = audited(&private, closed.join("new.txt"));

    editor.wait(|s| buffer_text(s, "new.txt").is_some());
    let seq = editor.type_text("x");
    editor.wait_text(seq, "new.txt", |t| t == "x");
    // Closed only now: ned would open the new file read-only.
    set_mode(&closed, 0o555).expect("a folder nobody may write to");
    let seq = editor.keys("C-x C-s");
    editor.wait_echo(seq, "save it as root?");
    let seq = editor.keys("y");
    editor.wait_echo(seq, "audit-create");

    editor.keys("M-x");
    editor.type_text("audit-osascript");
    editor.keys("RET");
    open_as_root(&mut editor, &locked);
    wait_for_file(&running, |t| t == "runs\n");
    assert_eq!(staged_folders(), 1);
    editor.keys("C-g");
    let deadline = Instant::now() + WAIT;
    while staged_folders() > 0 {
        assert!(
            Instant::now() < deadline,
            "the interrupted open leaves its folder"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    exit_without_saving(editor);
    set_mode(&closed, 0o755).expect("a folder that can be removed");
    assert_quiet(&audit);
}

/// Refuse each operation by name so an overwrite cannot pass for exclusive creation.
const REFUSING_SUDO: &str = r#"#!/bin/sh
cat >/dev/null
case "$3" in
    tee) echo audit-overwrite >&2 ;;
    cat) echo audit-read >&2 ;;
    */perl) case "$9" in
        absent) echo audit-create >&2 ;;
        /*) echo audit-read >&2 ;;
        any|*,*,*,*) echo audit-overwrite >&2 ;;
    esac ;;
esac
exit 1
"#;

fn programs(private: &Private, scripts: &[(&str, &str)]) -> PathBuf {
    let bin = private.root().join("bin");
    std::fs::create_dir(&bin).expect("a directory of programs");
    for (name, script) in scripts {
        let program = bin.join(name);
        std::fs::write(&program, script).expect("a script");
        set_mode(&program, 0o755).expect("an executable");
    }
    bin
}

/// The prefix argument makes `file.sudo_edit` prompt for a path.
fn open_as_root(editor: &mut CoreUi, file: &Path) -> InputSeq {
    editor.keys("C-u M-x");
    editor.type_text("file.sudo_edit");
    let seq = editor.keys("RET");
    editor.wait_echo(seq, "Find file");
    editor.type_text(file.to_str().expect("a UTF-8 path"));
    editor.keys("RET")
}

fn staged_folders() -> usize {
    let mine = format!("ned-root-{}-", std::process::id());
    std::fs::read_dir(std::env::temp_dir())
        .expect("the temporary directory")
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&mine))
        .count()
}

fn exit_without_saving(mut editor: CoreUi) {
    let seq = editor.keys("C-x C-c");
    editor.wait_echo(seq, "Save file ");
    let seq = editor.keys("n");
    editor.wait_echo(seq, "exit anyway?");
    editor.keys("y");
    editor.finish();
}

fn audited(private: &Private, file: PathBuf) -> (CoreUi, Audit) {
    let (installed, audited) = mpsc::channel();
    let installed = Mutex::new(installed);
    let plan = StartupPlan {
        info: StartupInfo::default(),
        files: vec![file.into()],
        notice: None,
    };
    let editor = CoreUi::start_on(
        private,
        plan,
        Box::new(move |report| {
            let me = audit::current_tid();
            let audit = Audit::install(Arc::new(move |tid| tid == me));
            let units = format!("{:?}", report.units);
            let _ = installed.lock().map(|tx| tx.send((report.ok(), units, audit)));
        }),
        real_services(),
    );
    let (loaded, units, audit) = audited.recv_timeout(WAIT).expect("startup.done is reached");
    assert!(loaded, "init.lua loads: {units}");
    (editor, audit.expect("the core thread is audited"))
}

fn assert_quiet(audit: &Audit) {
    let violations = audit.violations();
    assert!(
        violations.is_empty(),
        "the core thread made forbidden syscalls after startup.done ({} more not kept):\n{}",
        audit.omitted(),
        violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n\n")
    );
    println!("syscall audit: the core thread made no forbidden syscall after startup.done");
}

fn until_signalled(before: u64) {
    let deadline = Instant::now() + WAIT;
    while ned_lua::api::lua::test_signals() == before {
        assert!(Instant::now() < deadline, "audit-spin never started its loop");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "installs a seccomp filter on the core thread; run by `cargo xtask syscall-audit`"]
fn a_forbidden_syscall_on_the_core_thread_is_caught_with_its_stack() {
    let private = Private::new("audit-control").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let (installed, audited) = mpsc::channel();
    let installed = Mutex::new(installed);
    let editor = CoreUi::start(
        &private,
        StartupPlan::default(),
        Box::new(move |_| {
            let me = audit::current_tid();
            let audit = Audit::install(Arc::new(move |tid| tid == me));
            // Deliberately issue a forbidden stat as a control.
            let _ = std::fs::metadata(env!("CARGO_MANIFEST_DIR"));
            let _ = installed.lock().map(|tx| tx.send(audit));
        }),
    );
    let audit = audited
        .recv_timeout(WAIT)
        .expect("startup.done is reached")
        .expect("the core thread is audited");
    editor.quit();
    let violations = audit.violations();
    let stat = violations
        .iter()
        .find(|v| v.detail == env!("CARGO_MANIFEST_DIR"))
        .unwrap_or_else(|| panic!("the stat is caught: {violations:#?}"));
    assert_eq!(stat.thread, "ned-core");
    assert!(
        stat.backtrace.contains("a_forbidden_syscall_on_the_core_thread"),
        "the stack names the caller:\n{}",
        stat.backtrace
    );
    println!("syscall audit: a stat on the core thread is caught:\n{stat}");
}
