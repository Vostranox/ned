// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run the GUI core with the test thread acting as its UI.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use ned_app::assemble::{ServiceContext, ServiceOverrides};
use ned_app::runtime::{CoreFailure, CoreHooks, EarlyOptions, StartupInfo, StartupPlan};
use ned_base::{CancelToken, InputSeq, InterruptState};
use ned_display::{CorePhase, DisplayEvent, LifecycleEvent, QuitSource};
use ned_proc::{
    Capture, ChildContext, ExitInfo, ExitStatus, JobIo, JobSpec, Jobs, KillPolicy, OutputBatch, OutputSink,
    Owner, Session,
};
use support::Private;
use support::core::{self as core_ui, CoreUi, Spawned, WAIT, buffer_text, echo_text, shown_buffer};

const INIT_LUA: &str = r#"
ned.command.define("hello", { doc = "Say hello.", run = function(cx) cx.buffer:insert("hello ") end })
ned.keymap.set("global", "C-c h", "hello")
"#;

/// What `startup.done` reported: whether every unit loaded, and the units' names.
type Started = (bool, Vec<String>);

fn start(private: &Private, plan: StartupPlan) -> (CoreUi, Started) {
    start_on(private, plan, ServiceOverrides::default())
}

fn start_on(private: &Private, plan: StartupPlan, overrides: ServiceOverrides) -> (CoreUi, Started) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let core = CoreUi::start_on(
        private,
        plan,
        Box::new(move |report| {
            let units = report.units.iter().map(|u| u.name.to_string()).collect();
            let _ = tx.lock().map(|tx| tx.send((report.ok(), units)));
        }),
        overrides,
    );
    let started = rx.recv_timeout(WAIT).expect("startup.done is reached");
    (core, started)
}

fn exit_from_palette(core: &mut CoreUi) -> InputSeq {
    core.keys("M-x");
    core.type_text("editor.exit");
    core.keys("RET")
}

#[test]
fn safe_mode_skips_the_users_code_and_says_why() {
    let private = Private::new("safe").expect("a private directory");
    private.init_lua(INIT_LUA).expect("init.lua is written");
    fs::write(
        private.config().join("settings.toml"),
        "[keys]\nscheme = \"ned-adv360\"\n",
    )
    .expect("settings.toml is written");
    let plan = StartupPlan {
        info: StartupInfo {
            safe: true,
            bare: false,
        },
        files: vec![private.file("safe.txt", "").expect("a fixture").into()],
        notice: Some("[ned] Safe mode: user code disabled (ned --safe)".to_owned()),
    };
    let (mut core, (loaded, units)) = start(&private, plan);
    assert!(loaded);
    // Safe mode still loads the shipped scheme selected in settings.toml.
    assert_eq!(
        units,
        ["settings.toml", "scheme ned-adv360"],
        "no startup file ran"
    );
    core.wait(|s| echo_text(s).contains("Safe mode: user code disabled"));
    // The selected scheme starts in normal state.
    let seq = core.keys("t h");
    core.wait_text(seq, "safe.txt", |t| t == "h");
    // Undo to avoid a save prompt on exit.
    core.keys("M-x");
    core.type_text("undo.buffer");
    let seq = core.keys("RET");
    core.wait_text(seq, "safe.txt", str::is_empty);
    core.quit();
}

#[test]
fn safe_mode_uses_shipped_emacs_for_a_user_scheme() {
    let private = Private::new("safe-scheme").expect("a private directory");
    let schemes = private.config().join("keys");
    fs::create_dir_all(&schemes).expect("the schemes' directory");
    fs::write(
        private.config().join("settings.toml"),
        "[keys]\nscheme = \"mine\"\n",
    )
    .expect("settings.toml is written");
    fs::write(
        schemes.join("mine.lua"),
        "return { inherits = \"emacs\", maps = { global = { [\"<f9>\"] = \"help.lossage\" } } }\n",
    )
    .expect("the scheme is written");
    let plan = StartupPlan {
        info: StartupInfo {
            safe: true,
            bare: false,
        },
        files: Vec::new(),
        notice: None,
    };
    let (mut core, (loaded, units)) = start(&private, plan);
    assert!(loaded);
    assert_eq!(
        units,
        ["settings.toml", "scheme emacs"],
        "the user's scheme is user code"
    );
    core.wait(|s| {
        buffer_text(s, "Messages").is_some_and(|text| {
            text.contains("keys.scheme: mine is yours, which this start skips; using emacs")
        })
    });
    core.quit();
}

const KEPT_ASIDE: &str = "[ned][warning] a corrupt state file was kept aside as ";

#[test]
fn the_stores_load_after_startup_and_report_a_corrupt_file_in_messages() {
    let private = Private::new("stores").expect("a private directory");
    let history = private.state().join("history.jsonl");
    fs::create_dir_all(private.state()).expect("the state directory");
    fs::write(&history, "not a journal\n").expect("a corrupt history");
    let mut core = CoreUi::start_on(
        &private,
        StartupPlan::default(),
        Box::new(|_| {}),
        core_ui::real_services(),
    );
    let shown = core.wait(|s| buffer_text(s, "Messages").is_some_and(|text| text.contains(KEPT_ASIDE)));
    assert_eq!(
        shown.status.phase,
        CorePhase::Running,
        "the stores load after startup.done"
    );
    let messages = buffer_text(&shown, "Messages").unwrap_or_default();
    let aside = messages
        .lines()
        .find_map(|line| line.strip_prefix(KEPT_ASIDE))
        .map(PathBuf::from)
        .expect("the warning names the copy");
    assert_eq!(
        fs::read_to_string(&aside).expect("the corrupt file is kept"),
        "not a journal\n"
    );
    let fresh = fs::read_to_string(&history).expect("the history starts anew");
    assert!(fresh.starts_with("{\"format\":\"ned.history\""), "{fresh:?}");
    core.quit();
}

#[test]
fn a_raw_prefix_saves_every_modified_file_and_asks_only_the_confirmation() {
    let private = Private::new("exit-save").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let a = private.file("a.txt", "alpha\n").expect("a fixture");
    let plan = StartupPlan {
        info: StartupInfo::default(),
        files: vec![a.clone().into()],
        notice: None,
    };
    let (mut core, _) = start(&private, plan);
    let seq = core.type_text("x");
    core.wait_text(seq, "a.txt", |t| t == "xalpha\n");
    let seq = core.keys("C-u C-x C-c");
    core.wait_echo(seq, core_ui::confirm_exit());
    assert_eq!(
        fs::read_to_string(&a).expect("a.txt"),
        "xalpha\n",
        "saved without a question"
    );
    let seq = core.keys("n");
    core.wait(|s| s.input_seq >= seq && !echo_text(s).contains(core_ui::confirm_exit()));
    assert!(
        !core.exits_within(Duration::from_millis(300)),
        "`n` to the confirmation keeps the editor running"
    );
    core.quit();
}

fn sleeping_terminal_lua() -> String {
    let sleep = ned_platform::test_tools::posix_tool("sleep");
    format!(
        r#"
local sleep = [[{}]]
ned.command.define("sleeper", {{
  doc = "Start a terminal that sleeps.",
  run = function() ned.terminal.open {{ cmd = {{ sleep, "60" }}, name = "sleeper", placement = "hidden" }} end,
}})
ned.keymap.set("global", "C-c t", "sleeper")
"#,
        sleep.to_string_lossy()
    )
}

#[test]
fn a_running_terminal_is_asked_about_after_the_modified_files_and_skips_the_confirmation() {
    let private = Private::new("exit-term").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    private
        .init_lua(&sleeping_terminal_lua())
        .expect("init.lua is written");
    let a = private.file("a.txt", "alpha\n").expect("a fixture");
    let plan = StartupPlan {
        info: StartupInfo::default(),
        files: vec![a.into()],
        notice: None,
    };
    let mut core = CoreUi::start_on(&private, plan, Box::new(|_| {}), core_ui::real_services());
    core.wait_for("startup with a.txt open", |s| {
        s.status.phase == CorePhase::Running && s.buffers.by_name("a.txt").is_some()
    });
    let seq = core.keys("C-c t");
    core.wait_terminal(seq, "sleeper");
    let seq = core.type_text("x");
    core.wait_text(seq, "a.txt", |t| t == "xalpha\n");
    let seq = core.keys("C-x C-c");
    core.wait_echo(seq, "Save file ");
    let seq = core.keys("n");
    core.wait_echo(seq, "1 unsaved (a.txt); exit anyway? (y or n)");
    let seq = core.keys("y");
    core.wait_echo(seq, "1 terminal has a running process (sleeper); kill and exit?");
    core.keys("y");
    assert!(
        core.exits_within(WAIT),
        "the terminal's question stands for the confirmation"
    );
    core.finish();
}

const EXIT_GUARD_LUA: &str = r#"
local allowed = false
ned.on("exit.query", function()
  if not allowed then ned.message("Finish the review first") end
  return allowed
end)
ned.command.define("allow-exit", { doc = "Let ned exit.", run = function() allowed = true end })
ned.keymap.set("global", "C-c a", "allow-exit")
"#;

#[test]
fn closing_the_window_and_quitting_from_the_menu_ask_before_discarding_edits() {
    fn menu_quit(core: &mut CoreUi) {
        core.lifecycle(LifecycleEvent::QuitRequested {
            source: QuitSource::Menu,
        });
    }
    for (name, request) in [
        ("close", CoreUi::close as fn(&mut CoreUi)),
        ("menu-quit", menu_quit),
    ] {
        let private = Private::new(name).expect("a private directory");
        private.with_area_keys().expect("settings.toml is written");
        let a = private.file("a.txt", "alpha\n").expect("a fixture");
        let plan = StartupPlan {
            info: StartupInfo::default(),
            files: vec![a.into()],
            notice: None,
        };
        let (mut core, _) = start(&private, plan);
        let seq = core.type_text("x");
        core.wait_text(seq, "a.txt", |t| t == "xalpha\n");
        request(&mut core);
        core.wait(|s| echo_text(s).contains("Save file "));
        core.keys("n");
        core.wait(|s| echo_text(s).contains("1 unsaved (a.txt); exit anyway? (y or n)"));
        assert!(!core.exits_within(Duration::from_millis(300)), "{name} must wait");
        core.keys("y");
        core.finish();
        assert!(
            recovered(&private).is_empty(),
            "the user agreed to discard the edits"
        );
    }
}

#[test]
fn the_trays_exit_on_a_server_without_windows_opens_one_to_ask_in() {
    let private = Private::new("tray-quit").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    keep_running_without_windows(&private);
    let a = private.file("a.txt", "alpha\n").expect("a fixture");
    let plan = StartupPlan {
        info: StartupInfo::default(),
        files: vec![a.into()],
        notice: None,
    };
    let (mut core, _) = start(&private, plan);
    let seq = core.type_text("x");
    core.wait_text(seq, "a.txt", |t| t == "xalpha\n");
    core.lose_window();
    core.lifecycle_windowless(LifecycleEvent::QuitRequested {
        source: QuitSource::Tray,
    });
    core.wait(|s| !s.frames.is_empty() && echo_text(s).contains("Save file "));
    core.keys("n");
    core.wait(|s| echo_text(s).contains("1 unsaved (a.txt); exit anyway? (y or n)"));
    core.keys("y");
    core.finish();
    assert!(
        recovered(&private).is_empty(),
        "an end through the questions keeps no copies"
    );
}

#[test]
fn the_trays_exit_on_a_server_without_windows_lets_an_exit_query_hook_refuse() {
    let private = Private::new("tray-quit-hook").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    keep_running_without_windows(&private);
    private.init_lua(EXIT_GUARD_LUA).expect("init.lua is written");
    let (mut core, (loaded, _)) = start(&private, StartupPlan::default());
    assert!(loaded, "init.lua loads");
    core.lose_window();
    core.lifecycle_windowless(LifecycleEvent::QuitRequested {
        source: QuitSource::Tray,
    });
    core.wait(|s| !s.frames.is_empty() && echo_text(s).contains("Finish the review first"));
    assert!(
        !core.exits_within(Duration::from_millis(300)),
        "the hook's veto keeps the server running"
    );
    core.keys("C-c a");
    core.lifecycle(LifecycleEvent::QuitRequested {
        source: QuitSource::Tray,
    });
    core.wait(|s| echo_text(s).contains(core_ui::confirm_exit()));
    core.keys("y");
    core.finish();
}

#[test]
fn forced_exits_keep_unsaved_text_without_asking() {
    let quit = |source| LifecycleEvent::QuitRequested { source };
    for (name, event) in [
        ("ui-ended", quit(QuitSource::Ended)),
        ("session-end", LifecycleEvent::SessionEnding),
        ("interrupt", quit(QuitSource::Signal)),
    ] {
        ends_without_questions_keeping_the_text(name, |core| core.lifecycle(event));
    }
}

#[test]
fn the_sessions_end_keeps_an_untitled_draft() {
    let private = Private::new("session-end-untitled").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    private
        .init_lua("ned.opt.files.start_untitled = true")
        .expect("init.lua is written");
    let (mut core, (loaded, _)) = start(&private, StartupPlan::default());
    assert!(loaded, "init.lua loads");
    let seq = core.type_text("a draft");
    core.wait_text(seq, "Untitled", |t| t == "a draft");
    core.lifecycle(LifecycleEvent::SessionEnding);
    core.finish();
    assert_eq!(recovered(&private), ["a draft"]);
}

#[test]
fn a_quit_with_no_display_to_ask_on_ends_without_questions_and_keeps_the_text() {
    ends_without_questions_keeping_the_text("quit-no-display", |core| {
        core.display(DisplayEvent::Missing {
            reason: Arc::from("no WAYLAND_DISPLAY"),
        });
        core.lifecycle_windowless(LifecycleEvent::QuitRequested {
            source: QuitSource::Menu,
        });
    });
}

#[test]
fn a_file_the_platform_cannot_open_is_reported_and_the_next_one_visited() {
    // An overlong name fails even as root. A missing file would open a new buffer.
    let private = Private::new("open-files-fail").expect("a private directory");
    let name = format!("{}.txt", "n".repeat(300));
    let refused = private.project().join(&name);
    let why = fs::metadata(&refused).expect_err("no file system holds the name");
    assert_ne!(
        why.kind(),
        std::io::ErrorKind::NotFound,
        "the name is refused, not missing"
    );
    let b = private.file("b.txt", "bravo\n").expect("a fixture");
    let (mut core, _) = start(&private, StartupPlan::default());
    core.lifecycle(LifecycleEvent::OpenFiles(vec![refused, b]));
    core.wait(|s| {
        shown_buffer(s).as_deref() == Some("b.txt")
            && buffer_text(s, "Messages").is_some_and(|m| m.contains(&name))
    });
    core.quit();
}

#[test]
fn a_server_without_windows_opens_one_for_the_dock_and_for_files() {
    let private = Private::new("reopen").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    keep_running_without_windows(&private);
    let b = private.file("b.txt", "bravo\n").expect("a fixture");
    let (mut core, _) = start(&private, StartupPlan::default());
    core.lose_window();
    core.lifecycle_windowless(LifecycleEvent::Reopen);
    core.wait(|s| !s.frames.is_empty());
    core.lose_window();
    core.lifecycle_windowless(LifecycleEvent::OpenFiles(vec![b]));
    core.wait(|s| !s.frames.is_empty() && shown_buffer(s).as_deref() == Some("b.txt"));
    core.lifecycle(LifecycleEvent::QuitRequested {
        source: QuitSource::Menu,
    });
    core.wait(|s| echo_text(s).contains(core_ui::confirm_exit()));
    core.keys("y");
    core.finish();
}

fn ends_without_questions_keeping_the_text(name: &str, end: impl FnOnce(&mut CoreUi)) {
    let private = Private::new(name).expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let a = private.file("a.txt", "alpha\n").expect("a fixture");
    let plan = StartupPlan {
        info: StartupInfo::default(),
        files: vec![a.into()],
        notice: None,
    };
    let (mut core, _) = start(&private, plan);
    let seq = core.type_text("x");
    core.wait_text(seq, "a.txt", |t| t == "xalpha\n");
    end(&mut core);
    core.finish();
    assert_eq!(recovered(&private), ["xalpha\n"], "the unsaved text is kept");
}

fn keep_running_without_windows(private: &Private) {
    let path = private.config().join("settings.toml");
    let mut settings = fs::read_to_string(&path).unwrap_or_default();
    settings.push_str("\n[server]\npersistent = true\n");
    fs::write(path, settings).expect("settings.toml is written");
}

fn recovered(private: &Private) -> Vec<String> {
    let mut texts = Vec::new();
    for session in support::recovery_sessions(&private.state()) {
        let manifest = support::read_text(&session.join("MANIFEST"));
        for copy in ned_platform::fs::rescue_format::parse_manifest(&manifest) {
            let path = session.join(copy.name);
            if path.is_file() {
                texts.push(support::read_text(&path));
            }
        }
    }
    texts.sort();
    texts
}

fn spawn_with(
    private: &Private,
    early: Box<dyn FnOnce(&EarlyOptions) + Send>,
) -> (Spawned, mpsc::Receiver<Result<(), CoreFailure>>) {
    spawn_with_on(private, early, ServiceOverrides::default())
}

fn spawn_with_on(
    private: &Private,
    early: Box<dyn FnOnce(&EarlyOptions) + Send>,
    overrides: ServiceOverrides,
) -> (Spawned, mpsc::Receiver<Result<(), CoreFailure>>) {
    let (exited_tx, exited) = mpsc::channel();
    let hooks = CoreHooks {
        early,
        started: Box::new(|_| {}),
        exited: Box::new(move |ended| {
            let _ = exited_tx.send(ended);
        }),
    };
    (
        core_ui::spawn_on(private, StartupPlan::default(), hooks, overrides),
        exited,
    )
}

#[test]
fn a_core_that_fails_still_says_how_it_ended() {
    let private = Private::new("failure").expect("a private directory");
    let (spawned, exited) = spawn_with(
        &private,
        Box::new(|_| panic!("the early configuration cannot be sent")),
    );
    let ended = exited
        .recv_timeout(WAIT)
        .expect("the binary hears the end of a core that panicked");
    assert!(matches!(ended, Err(CoreFailure::Panicked(_))), "{ended:?}");
    spawned.core.join().expect("the thread itself ends cleanly");
}

#[test]
fn the_core_ends_once_its_ui_is_gone() {
    let private = Private::new("orphan").expect("a private directory");
    let (spawned, exited) = spawn_with(&private, Box::new(|_| {}));
    let Spawned { ui, woken, core, .. } = spawned;
    woken.recv_timeout(WAIT).expect("the editor publishes");
    // The editor's own exit handle must not keep the input channel open.
    drop(ui);
    let ended = exited
        .recv_timeout(WAIT)
        .expect("the loop ends once its lane closes");
    assert!(ended.is_ok(), "{ended:?}");
    core.join().expect("the thread ends cleanly");
}

#[test]
fn interrupt_keys_reach_a_spinning_init_lua_before_the_first_snapshot() {
    use ned_app::headless::fakes::FakeUi;
    use ned_display::{InputOrigin, KeyInput};
    use ned_lua::unit::{self, UnitOptions};

    for (setup, stop) in [
        ("", "C-g"),
        (r#"ned.opt.keys.interrupt_keys = { "<f7>" }"#, "<f7>"),
    ] {
        let private = Private::new("startup-interrupt").expect("a private directory");
        private
            .init_lua(&format!("{setup}\nwhile true do end"))
            .expect("init.lua");
        let (parts, ui, _woken, services) = core_ui::parts(&private, ServiceOverrides::default());
        // Run the startup file before polling the loop, so no redisplay can help the window.
        tokio::task::LocalSet::new().block_on(&services, async {
            let editor = ned_app::assemble::build_core(parts).expect("the core starts");
            let window = std::thread::spawn(move || {
                let mut ui = FakeUi::new(ui, Arc::default());
                let deadline = Instant::now() + WAIT;
                while ui
                    .parts()
                    .interrupt
                    .busy_for()
                    .is_none_or(|busy| busy < Duration::from_millis(20))
                {
                    assert!(Instant::now() < deadline, "the startup unit never ran");
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(!ui.parts().snapshots.pending());
                if stop != "C-g" {
                    ui.key(KeyInput::spec("C-g").remove(0), InputOrigin::Interactive);
                    assert!(
                        ui.parts().interrupt.last_interrupt().is_none(),
                        "the old key was replaced"
                    );
                }
                ui.key(KeyInput::spec(stop).remove(0), InputOrigin::Interactive);
                ui
            });
            let reports = unit::run_init(editor.core(), &private.config(), &UnitOptions::startup()).await;
            let ui = window.join().expect("the window sent the interrupt");
            let log = reports
                .iter()
                .flat_map(|unit| unit.lines())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(log.contains(&format!("init.lua: interrupted ({stop})")), "{log}");
            assert_eq!(
                ui.parts().snapshots.interrupt_keys()[0].to_string(),
                "C-g",
                "rollback"
            );
        });
    }
}

/// Spawning a job does not yield, so the marker and the loop belong to the same busy
/// period. With `ned.fs.write` the marker could appear before the task resumes.
fn spinning_task(spinning: &Path) -> String {
    format!(
        "ned.spawn(function() ned.job.spawn {{ cmd = {{ [==[{}]==], [==[{}]==] }} }} while true do end end)",
        ned_platform::test_tools::posix_tool("touch").to_string_lossy(),
        spinning.display()
    )
}

fn spin_forever(private: &Private) -> PathBuf {
    let spinning = private.root().join("spinning");
    private
        .init_lua(&spinning_task(&spinning))
        .expect("init.lua is written");
    spinning
}

fn spawn_spinning(private: &Private) -> (Spawned, mpsc::Receiver<Result<(), CoreFailure>>) {
    spawn_with_on(private, Box::new(|_| {}), core_ui::real_services())
}

fn until_spinning(spinning: &Path, interrupt: &InterruptState) {
    let since = Instant::now();
    while !spinning.exists() || interrupt.busy_for().is_none() {
        assert!(
            since.elapsed() < WAIT,
            "the task never spun: its job's file {}, the core {}",
            if spinning.exists() { "exists" } else { "is missing" },
            if interrupt.busy_for().is_some() {
                "busy"
            } else {
                "idle"
            }
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_rebound_quit_key_interrupts_runaway_lua() {
    let private = Private::new("rebound-quit").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    let spinning = private.root().join("spinning");
    private
        .init_lua(&format!(
            r#"ned.opt.keys.interrupt_keys = {{ "<f9>" }}
ned.keymap.set("global", "<f9>", "keyboard.quit_dwim")
ned.command.define("spin", {{ doc = "Spin until interrupted.", run = function()
  {}
end }})
ned.keymap.set("global", "<f8>", "spin")
"#,
            spinning_task(&spinning)
        ))
        .expect("init.lua is written");
    let (mut core, (loaded, units)) = start_on(&private, StartupPlan::default(), core_ui::real_services());
    assert!(loaded, "init.lua loads: {units:?}");
    assert_eq!(core.interrupt_keys()[0].to_string(), "<f9>");
    core.keys("<f8>");
    until_spinning(&spinning, core.interrupt());
    let seq = core.keys("<f9>");
    core.wait_for("the interrupt of <f9>", |s| {
        s.input_seq >= seq && s.status.interrupt.is_some()
    });
    core.quit();
}

/// Serialize signal tests because every editor in this process receives the signal.
static SIGNALS: Mutex<()> = Mutex::new(());

fn signal_self(signal: &str) {
    ned_platform::test_tools::terminate_self(signal == "HUP");
}

/// The exit hook leaves a marker in a new buffer. Existing buffers, including Messages,
/// stop accepting edits when exit is decided.
const EXIT_MARKER_LUA: &str = r#"
ned.on("exit", function()
  ned.buffer.create { name = "exit marker", text = "Leaving on a signal" }
end)
"#;

#[test]
fn a_termination_signal_runs_the_exit_sequence_without_asking() {
    let _turn = SIGNALS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let private = Private::new("sigterm").expect("a private directory");
    private.with_area_keys().expect("settings.toml is written");
    private.init_lua(EXIT_MARKER_LUA).expect("init.lua is written");
    let a = private.file("a.txt", "alpha\n").expect("a fixture");
    let plan = StartupPlan {
        info: StartupInfo::default(),
        files: vec![a.into()],
        notice: None,
    };
    let (mut core, (loaded, _)) = start(&private, plan);
    assert!(loaded, "init.lua loads");
    core.exit_on_termination();
    let seq = core.type_text("x");
    core.wait_text(seq, "a.txt", |t| t == "xalpha\n");
    signal_self("TERM");
    assert!(
        core.exits_within(WAIT),
        "the signal ends the editor without a question"
    );
    assert_eq!(
        core.rescued("exit marker").as_deref(),
        Some("Leaving on a signal"),
        "the exit event fired"
    );
    core.finish();
}

#[test]
fn a_termination_signal_interrupts_a_core_stuck_in_lua() {
    let _turn = SIGNALS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let private = Private::new("sighup-stuck").expect("a private directory");
    let spinning = spin_forever(&private);
    let (spawned, exited) = spawn_spinning(&private);
    spawned.exit_on_termination();
    until_spinning(&spinning, &spawned.ui.interrupt);
    // The core cannot read the shutdown request until an interrupt breaks the Lua loop.
    signal_self("HUP");
    let ended = exited.recv_timeout(WAIT).expect("the stuck core ends");
    assert!(ended.is_ok(), "{ended:?}");
    spawned.core.join().expect("the thread ends cleanly");
}

struct Ignored;

impl OutputSink for Ignored {
    fn batch(&mut self, _batch: OutputBatch) {}

    fn exited(&mut self, _info: &ExitInfo) {}
}

#[test]
fn the_exit_sequence_runs_every_jobs_kill_policy() {
    let private = Private::new("exit-jobs").expect("a private directory");
    let built = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&built);
    let overrides = ServiceOverrides {
        jobs: Some(Arc::new(move |cx: &ServiceContext<'_>| {
            let jobs = Jobs::start(cx.rt.clone(), Arc::clone(cx.env)).expect("the job service starts");
            *slot.lock().expect("the slot") = Some(jobs.clone());
            jobs
        })),
        ..ServiceOverrides::default()
    };
    private.with_area_keys().expect("settings.toml is written");
    let mut core = CoreUi::start_on(&private, StartupPlan::default(), Box::new(|_| {}), overrides);
    let jobs = built
        .lock()
        .expect("the slot")
        .take()
        .expect("the assembly built the job service");
    let job = jobs.spawn(
        JobSpec {
            program: ned_platform::test_tools::posix_tool("sleep"),
            args: vec!["30".into()],
            cwd: private.project(),
            context: ChildContext::Job,
            extra_env: Vec::new(),
            io: JobIo::Pipes {
                stdin: false,
                stdout: Capture::Discard,
                stderr: Capture::Discard,
            },
            input: None,
            label: "sleeper".to_owned(),
            session: Session::Group,
            owner: Owner::Editor,
            kill: KillPolicy::terminal(),
            cancel: CancelToken::detached(),
            query_on_exit: false,
        },
        Box::new(Ignored),
    );
    let waiter = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    waiter.block_on(job.started()).expect("the job starts");
    let seq = exit_from_palette(&mut core);
    core.wait_echo(seq, core_ui::confirm_exit());
    core.keys("y");
    assert!(core.exits_within(WAIT), "the exit sequence ends");
    // The services still run: only the exit sequence's kill policy can have ended `sleep 30` by now.
    let exit = waiter
        .block_on(async { tokio::time::timeout(Duration::from_secs(1), job.exited()).await })
        .expect("the job ended within the exit sequence");
    assert!(matches!(exit.status, ExitStatus::Signal(_)), "{exit:?}");
    core.finish();
}
