// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! During a slow lookup, queued keys belong to the pending picker. A new prompt or
//! frame takes only subsequent keys. Failure or cancellation discards the queue.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use ned_app::assemble::ServiceOverrides;
use ned_app::headless::{ClockMode, Harness, HarnessOpts};
use ned_base::FrameId;
use ned_core::AsyncCx;
use ned_core::command::dispatch::{ResolvedCall, dispatch};
use ned_core::command::{Handler, InvokeOrigin, Prefix};
use ned_core::runtime::PendingMenuInput;
use ned_display::{InputEvent, InputOrigin, KeySeq, UiMsg};
use ned_lua::Vm;
use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};
use tokio::sync::watch;

/// Past the input gate's 200 ms, after which other commands let the keys go on.
const PAST_GATE: Duration = Duration::from_millis(400);

const MARKER: &str = "held-marker";

#[derive(Clone, Copy, PartialEq)]
enum Check {
    Held,
    Done,
    Lost,
}

const GATED: &str = "gated";
const NOTES: &str = "notes.txt";

struct HeldMarker {
    inner: Arc<dyn Vfs>,
    check: watch::Receiver<Check>,
}

impl Vfs for HeldMarker {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.inner.read(p)
    }

    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        if !p.ends_with(GATED) && !p.ends_with(NOTES) {
            return self.inner.stat(p);
        }
        let stat = self.inner.stat(p);
        let mut check = self.check.clone();
        Box::pin(async move {
            let _ = check.wait_for(|check| *check != Check::Held).await;
            stat.await
        })
    }

    fn stat_many_checked(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
        if !paths.iter().any(|p| p.ends_with(MARKER)) {
            return self.inner.stat_many_checked(paths);
        }
        let mut check = self.check.clone();
        Box::pin(async move {
            let ended = check
                .wait_for(|check| *check != Check::Held)
                .await
                .map(|c| *c)
                .ok();
            if ended == Some(Check::Lost) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            self.inner.stat_many_checked(paths).await
        })
    }

    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        self.inner.canonicalize(p)
    }

    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.inner.list_dir(p)
    }

    fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.inner.save(p, data, request)
    }

    fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.inner.create_dir_all(p)
    }

    fn write_exclusive(&self, p: &Path, data: Bytes, mode: Option<u32>) -> BoxFuture<'_, io::Result<()>> {
        self.inner.write_exclusive(p, data, mode)
    }
}

fn editor() -> (Harness, watch::Sender<Check>) {
    let (release, check) = watch::channel(Check::Held);
    let mut h = Harness::new(HarnessOpts {
        clock: ClockMode::Manual,
        cols: 100,
        rows: 30,
        files: vec![
            (MARKER.to_owned(), String::new()),
            ("main.rs".to_owned(), "fn other() {}\n".to_owned()),
            (format!("{GATED}/{NOTES}"), "note\n".to_owned()),
        ],
        services: ServiceOverrides {
            vfs: Some(Arc::new(move |inner| {
                Arc::new(HeldMarker {
                    inner,
                    check: check.clone(),
                }) as Arc<dyn Vfs>
            })),
            ..ServiceOverrides::default()
        },
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    eval(
        &mut h,
        &format!("ned.opt.prompt.layout = 'list'; ned.opt.project.root_markers = {{ {MARKER:?} }}"),
    );
    h.type_text("unsaved");
    (h, release)
}

fn release(h: &mut Harness, release: &watch::Sender<Check>) {
    release.send_replace(Check::Done);
    h.settle();
}

fn eval(h: &mut Harness, code: &str) {
    let source = code.to_owned();
    h.run("test.lua", move |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, "test.lua", &source)
    })
    .expect("the evaluation ran")
    .unwrap_or_else(|err| panic!("{code}: {err}"));
}

fn assert_picker(h: &mut Harness, picker: &str, input: &str) {
    eval(
        h,
        &format!(
            "local s = assert(ned.picker.session(), 'a picker is open')
             assert(s.picker == {picker:?} and s.input == {input:?}, s.picker .. ': ' .. s.input)"
        ),
    );
}

fn assert_no_picker(h: &mut Harness) {
    eval(h, "assert(ned.picker.session() == nil, 'no picker is open')");
}

/// Runs `command` in the focused frame from outside the keymaps, as ned-api's askpass runs its prompt.
fn dispatch_here(core: &AsyncCx, command: &str) {
    let call = core
        .read(|r| {
            let ed = r.editor();
            let frame = ed.focused_frame()?;
            Some(ResolvedCall {
                command: ed.reg.commands.id(command)?,
                keys: KeySeq::Keys(Default::default()),
                origin: InvokeOrigin::Lua,
                input: InputOrigin::Interactive,
                args: None,
                prefix: Some(Prefix::None),
                shift_translated: false,
                frame,
                view: ed.focused_view(frame)?,
                press: None,
            })
        })
        .expect("free")
        .expect("the command and a view");
    dispatch(core, call);
}

const PASSWORD: &str = r#"ned.prompt.text{prompt = "Password: ", masked = true}"#;
const TEXT: &str = r#"ned.prompt.text{prompt = "User: "}"#;
const QUESTION: &str = r#"ned.prompt.yes_no("Trust the host key? ")"#;

fn define_ask(h: &mut Harness, prompt: &str) {
    eval(
        h,
        &format!(
            r#"ned.command.define("test.ask", {{
                 doc = "Ask as a program does.",
                 run = function() answered = {prompt} end,
               }})"#
        ),
    );
}

fn ask(h: &mut Harness, prompt: &str) {
    define_ask(h, prompt);
    h.run("askpass", |core| async move { dispatch_here(&core, "test.ask") });
}

fn assert_answered(h: &mut Harness, answer: &str) {
    eval(h, &format!("assert(answered == {answer:?}, tostring(answered))"));
}

fn answer(h: &mut Harness, prompt: &str) {
    eval(h, "assert(answered == nil, tostring(answered))");
    if prompt == QUESTION {
        h.keys("y");
        eval(h, "assert(answered == true, tostring(answered))");
    } else {
        h.type_text("hunter2").keys("RET");
        assert_answered(h, "hunter2");
    }
}

fn run(h: &mut Harness, command: &str) {
    eval(
        h,
        &format!("ned.spawn(function() ned.command.run({command:?}) end)"),
    );
    h.settle();
}

fn define_grep_macro(h: &mut Harness, held: &watch::Sender<Check>) {
    run(h, "macro.start");
    h.keys("M-x grep.project RET");
    release(h, held);
    h.type_text("other").keys("RET");
    run(h, "macro.end");
    eval(h, "assert(ned.buffer.current().name == 'main.rs')");
    held.send_replace(Check::Held);
    eval(h, "ned.window.current():set_buffer(ned.buffer.get('scratch'))");
}

const PICKERS: [(&str, &str); 4] = [
    ("grep.project", "grep"),
    ("file.find_project", "find"),
    ("project.find_file", "files"),
    ("symbol.pick_project", "symbols"),
];

fn bind(h: &mut Harness, command: &str) {
    eval(h, &format!("ned.keymap.set('global', '<f5>', {command:?})"));
}

#[test]
fn commands_are_selectable_while_the_file_at_point_is_still_being_checked() {
    let (mut h, held) = editor();
    eval(
        &mut h,
        "ned.keymap.set('picker:commands', '<f7>', 'completion.next')",
    );
    h.type_text(" gated").keys("M-x").type_text("act.");
    h.wait_for(|h| h.screen().contains("act.next_symbol"), Duration::from_secs(5))
        .expect("identifier actions while stat is held");
    assert!(!h.screen().contains("act.find_here"));
    h.keys("<f7>");
    eval(&mut h, "selected = assert(ned.picker.session().current)");
    release(&mut h, &held);
    eval(&mut h, "assert(ned.picker.session().current == selected)");
    h.type_text("find_here").settle();
    eval(&mut h, "assert(ned.picker.session().current == 'act.find_here')");
}

#[test]
fn editing_after_a_target_refresh_prefers_the_exact_command() {
    let (mut h, held) = editor();
    eval(
        &mut h,
        r#"ned.command.define("test.commit", { doc = "Record the short name.", run = function() ran = "short" end })
           ned.command.define("test.commit_extend", { doc = "Record the long name.", run = function() ran = "long" end })"#,
    );
    h.keys("M-x test.commit_extend RET").settle();
    eval(&mut h, "assert(ran == 'long')");
    h.type_text(" gated").keys("M-x").type_text("test.com");
    h.wait_for(
        |h| h.screen().contains("test.commit_extend"),
        Duration::from_secs(5),
    )
    .expect("commands while stat is held");
    eval(
        &mut h,
        "assert(ned.picker.session().current == 'test.commit_extend')",
    );
    release(&mut h, &held);
    h.type_text("mit").keys("RET").settle();
    eval(&mut h, "assert(ran == 'short', ran)");
}

#[test]
fn the_buffer_picker_keeps_the_query_after_a_password_even_if_the_root_check_fails() {
    let (mut h, held) = editor();
    h.update(|cx| cx.editor().projects.clear());
    bind(&mut h, "buffer.switch");
    h.keys("<f5> s c").advance(PAST_GATE);
    ask(&mut h, PASSWORD);
    answer(&mut h, PASSWORD);
    h.type_text("scr");
    held.send_replace(Check::Lost);
    h.settle();
    assert_picker(&mut h, "buffers", "scr");
    assert_eq!(h.buffer("scratch"), "unsaved");
}

#[test]
fn project_switch_keeps_input_only_for_the_prompt_that_opens() {
    let (mut h, held) = editor();
    bind(&mut h, "project.switch");
    h.keys("<f5> o t h").settle();
    assert!(
        h.buffer("Messages").contains("No known projects"),
        "{}",
        h.screen()
    );
    assert_eq!(h.buffer("scratch"), "unsaved");

    let root = h.fixture().dir().to_owned();
    h.update(|cx| {
        cx.services()
            .store
            .document::<ned_store::schema::projects::Projects>("projects")
            .update(|projects| projects.visit(&root, "project", std::time::UNIX_EPOCH));
    });
    h.keys("<f5>").settle();
    h.type_text(&format!("{GATED}/{NOTES}")).keys("M-RET d i r");
    h.advance(PAST_GATE);
    assert!(h.screen().contains("Checking directory"), "{}", h.screen());
    release(&mut h, &held);
    assert!(h.buffer("Messages").contains("Not a directory"), "{}", h.screen());
    assert_no_picker(&mut h);
    h.type_text("x");
    assert_eq!(h.buffer("scratch"), "unsavedx");

    held.send_replace(Check::Held);
    h.keys("<f5>").settle();
    h.type_text(GATED).keys("M-RET d i r").advance(PAST_GATE);
    release(&mut h, &held);
    eval(&mut h, "assert(ned.picker.session().input == 'dir')");
    assert_eq!(h.buffer("scratch"), "unsavedx");
}

#[test]
fn keys_typed_during_the_lookup_reach_the_picker() {
    for (command, picker) in PICKERS {
        let (mut h, held) = editor();
        h.keys(&format!("M-x {command} RET")).type_text("ot");
        h.advance(PAST_GATE);
        assert!(h.screen().contains("Finding project for"), "{}", h.screen());
        h.type_text("h日");
        assert_eq!(h.buffer("scratch"), "unsaved", "the query typed for {command}");
        release(&mut h, &held);
        assert_picker(&mut h, picker, "oth日");
        h.keys("C-g");
        assert_eq!(h.buffer("scratch"), "unsaved", "{command}");
    }
}

#[test]
fn keys_typed_while_the_accepted_file_still_opens_never_edit_the_one_before() {
    let (mut h, held) = editor();
    h.keys("M-x file.find_project RET").advance(PAST_GATE);
    release(&mut h, &held);
    h.type_text("notes").settle();
    held.send_replace(Check::Held);
    h.keys("RET").type_text("a").advance(PAST_GATE).type_text("b");
    assert!(h.screen().contains("Opening"), "{}", h.screen());
    assert_eq!(h.buffer("scratch"), "unsaved");
    release(&mut h, &held);
    eval(
        &mut h,
        "assert(ned.buffer.current().name == 'notes.txt', ned.buffer.current().name)",
    );
    assert_eq!(h.buffer("scratch"), "unsaved");
}

#[test]
fn keys_typed_before_a_prompt_opens_never_answer_it() {
    for (command, picker) in PICKERS {
        for prompt in [PASSWORD, TEXT, QUESTION] {
            for asked_past_gate in [false, true] {
                let (mut h, held) = editor();
                h.keys(&format!("M-x {command} RET"))
                    .type_text("yarn日")
                    .keys("RET");
                if asked_past_gate {
                    h.advance(PAST_GATE);
                }
                ask(&mut h, prompt);
                h.advance(PAST_GATE);
                answer(&mut h, prompt);
                release(&mut h, &held);
                assert_picker(&mut h, picker, "");
                assert_eq!(h.buffer("scratch"), "unsaved", "{command}, {prompt}");
            }
        }
    }
    let (mut h, held) = editor();
    bind(&mut h, "grep.project");
    h.keys("M-x <f5>")
        .advance(PAST_GATE)
        .type_text("yarn")
        .keys("RET");
    ask(&mut h, QUESTION);
    answer(&mut h, QUESTION);
    release(&mut h, &held);
    assert_picker(&mut h, "grep", "");
    assert_eq!(h.buffer("scratch"), "unsaved");
}

#[test]
fn keys_on_their_way_when_a_prompt_opens_never_answer_it() {
    for prompt in [PASSWORD, QUESTION] {
        for asked_past_gate in [false, true] {
            let (mut h, held) = editor();
            define_ask(&mut h, prompt);
            h.keys("M-x grep.project RET");
            if asked_past_gate {
                h.advance(PAST_GATE);
            }
            // The prompt opens before the editor dequeues the keys.
            h.run("askpass", |core| async move {
                let vm = Vm::of(&core).expect("the editor has a VM");
                vm.eval(&core, "feed.lua", "ned.input.feed('y a r n RET')")
                    .expect("fed");
                dispatch_here(&core, "test.ask");
            });
            answer(&mut h, prompt);
            release(&mut h, &held);
            assert_picker(&mut h, "grep", "");
            assert_eq!(h.buffer("scratch"), "unsaved");
        }
    }
}

#[test]
fn keys_a_slow_menu_gives_back_never_answer_a_password_prompt() {
    let (mut h, held) = editor();
    eval(
        &mut h,
        r#"ned.command.define("test.menu", { doc = "Open a menu.", run = function() end })
           ned.keymap.set("global", "<f5>", "grep.project")
           ned.keymap.set("global", "<f6>", "test.menu")"#,
    );
    h.update(|cx| {
        let commands = &mut cx.editor().reg.commands;
        let id = commands.id("test.menu").expect("the command");
        commands.get_mut(id).expect("the command").handler = Handler::Async(|core, inv, _| {
            Box::pin(async move {
                let input = core.update(|cx| PendingMenuInput::begin(cx, &inv))?;
                core.services().clock.sleep(PAST_GATE).await;
                input.opened();
                Ok(())
            })
        });
    });
    // The menu's command held these and gives them back in front of the queue.
    h.keys("<f6> <f5> o t h RET").advance(PAST_GATE);
    ask(&mut h, PASSWORD);
    answer(&mut h, PASSWORD);
    release(&mut h, &held);
    assert_picker(&mut h, "grep", "");
    assert_eq!(h.buffer("scratch"), "unsaved");
}

#[test]
fn a_password_prompt_keeps_its_keys_when_the_lookup_fails() {
    let (mut h, held) = editor();
    eval(
        &mut h,
        r#"ned.command.define("test.retry", {
             doc = "Open another picker on failure.",
             run = function()
               if not pcall(ned.command.run, "grep.project") then
                 ned.command.run("buffer.switch")
               end
             end,
           })"#,
    );
    h.keys("M-x test.retry RET");
    ask(&mut h, PASSWORD);
    h.type_text("hun");
    held.send_replace(Check::Lost);
    h.settle();
    assert_no_picker(&mut h);
    h.type_text("ter2").keys("RET");
    assert_answered(&mut h, "hunter2");
    assert_picker(&mut h, "buffers", "");
    assert_eq!(h.buffer("scratch"), "unsaved");
}

#[test]
fn a_password_left_for_the_window_does_not_take_the_window_s_keys_when_the_lookup_ends() {
    let (mut h, held) = editor();
    h.keys("M-x grep.project RET").advance(PAST_GATE);
    ask(&mut h, PASSWORD);
    h.type_text("hun").keys("C-x o");
    release(&mut h, &held);
    assert_no_picker(&mut h);
    h.type_text(" file");
    assert_eq!(h.buffer("scratch"), "unsaved file");
    h.keys("C-x o").type_text("ter2").keys("RET");
    assert_answered(&mut h, "hunter2");
    assert_picker(&mut h, "grep", "");
}

#[test]
fn a_query_typed_for_a_picker_started_from_a_menu_runs_nothing_in_the_menu() {
    let (mut h, held) = editor();
    eval(
        &mut h,
        r#"ran = "nothing"
           ned.command.define("test.first", { doc = "Say that it ran.", run = function() ran = "first" end })
           ned.menu.define {
             name = "test.actions", title = "Choices",
             groups = { { title = "Run",
               { "f", "First", command = "test.first" },
               { "p", "Grep", command = "grep.project", stay = true },
             } },
           }
           ned.menu.open("test.actions")"#,
    );
    h.settle();
    assert!(h.screen().contains("Choices"), "{}", h.screen());
    h.keys("p").advance(PAST_GATE).type_text("f");
    release(&mut h, &held);
    eval(&mut h, "assert(ran == 'nothing', ran)");
    assert_picker(&mut h, "grep", "f");
}

#[test]
fn a_cancelled_password_leaves_nothing_for_the_file() {
    for asked_past_gate in [false, true] {
        let (mut h, held) = editor();
        h.keys("M-x grep.project RET");
        if asked_past_gate {
            h.advance(PAST_GATE);
        }
        ask(&mut h, PASSWORD);
        // Quit cancels the password prompt and the lookup. Only later keys reach the file.
        h.type_text("sec").keys("C-g r e t");
        h.advance(PAST_GATE);
        eval(&mut h, "assert(answered == nil, tostring(answered))");
        assert_eq!(
            h.buffer("scratch"),
            "unsavedret",
            "asked past the gate: {asked_past_gate}"
        );
        release(&mut h, &held);
        assert_no_picker(&mut h);
    }
}

#[test]
fn a_quit_stops_the_lookup_and_the_keys_after_it_reach_the_file() {
    for quit in ["C-g", "ESC"] {
        for past_gate in [false, true] {
            let (mut h, held) = editor();
            // ESC is no interrupt key here.
            eval(&mut h, r#"ned.keymap.set("global", "ESC", "keyboard.quit_dwim")"#);
            h.keys("M-x grep.project RET");
            if past_gate {
                h.advance(PAST_GATE);
            }
            // Keep the quit and surrounding keys in one batch to test where the queue splits.
            h.keys(&format!("o {quit} x y"));
            assert_eq!(
                h.buffer("scratch"),
                "unsavedxy",
                "{quit}, past the gate: {past_gate}"
            );
            release(&mut h, &held);
            assert_no_picker(&mut h);
            assert_eq!(h.buffer("scratch"), "unsavedxy", "{quit}");
        }
    }
}

#[test]
fn a_failed_lookup_throws_away_the_query_typed_for_its_picker() {
    for (command, _) in PICKERS {
        for past_gate in [false, true] {
            let (mut h, held) = editor();
            h.keys(&format!("M-x {command} RET"));
            if past_gate {
                h.advance(PAST_GATE);
            }
            h.type_text("o").wheel((0.0, 1.0), false).type_text("th");
            held.send_replace(Check::Lost);
            h.settle();
            assert!(
                h.buffer("Messages").contains("connection aborted"),
                "{}",
                h.screen()
            );
            assert_no_picker(&mut h);
            assert_eq!(
                h.buffer("scratch"),
                "unsaved",
                "{command}, past the gate: {past_gate}"
            );
            h.type_text("x");
            assert_eq!(h.buffer("scratch"), "unsavedx", "{command}");
        }
    }
}

#[test]
fn keys_typed_for_a_picker_never_answer_a_question_of_the_script_that_runs_it() {
    let (mut h, held) = editor();
    eval(
        &mut h,
        r#"ned.command.define("test.outer", {
             doc = "Run a picker and ask when it fails.",
             run = function()
               if not pcall(ned.command.run, "grep.project") then
                 answered = ned.prompt.yes_no("Retry? ")
               end
             end,
           })"#,
    );
    h.keys("M-x test.outer RET").type_text("yarn");
    held.send_replace(Check::Lost);
    h.settle();
    assert!(h.screen().contains("Retry?"), "{}", h.screen());
    answer(&mut h, QUESTION);
    assert_eq!(h.buffer("scratch"), "unsaved");
}

#[test]
fn a_macro_stops_at_a_prompt_asked_during_the_lookup() {
    for prompt in [PASSWORD, QUESTION] {
        let (mut h, held) = editor();
        define_grep_macro(&mut h, &held);
        eval(&mut h, r#"ned.keymap.set("global", "<f7>", "macro.call")"#);
        // Neither typed nor scripted keys queued before the prompt may answer it.
        h.keys("<f7> y a").type_text("rn").keys("RET");
        eval(&mut h, "ned.input.feed('y RET')");
        ask(&mut h, prompt);
        answer(&mut h, prompt);
        assert!(
            h.buffer("Messages").contains("Keyboard macro stopped"),
            "{}",
            h.screen()
        );
        release(&mut h, &held);
        assert_picker(&mut h, "grep", "");
        h.keys("C-g").type_text("x");
        assert_eq!(h.buffer("scratch"), "unsavedx", "{prompt}");
    }
}

#[test]
fn a_password_prompt_that_closes_at_once_lets_no_macro_key_into_the_file() {
    let (mut h, held) = editor();
    define_grep_macro(&mut h, &held);
    run(&mut h, "macro.call");
    define_ask(&mut h, PASSWORD);
    h.run("askpass", |core| async move {
        dispatch_here(&core, "test.ask");
        dispatch_here(&core, "prompt.abort");
    });
    h.settle();
    assert_eq!(h.buffer("scratch"), "unsaved");
    release(&mut h, &held);
    assert_eq!(h.buffer("scratch"), "unsaved");
}

const FED: [(&str, &str); 2] = [("", "<f5>"), ("M-x", "RET")];

fn feed(h: &mut Harness, command: &str, (typed, run): (&str, &str), keys: &str) {
    bind(h, command);
    if !typed.is_empty() {
        h.keys(typed);
        h.type_text(command);
    }
    eval(h, &format!("ned.input.feed('{run} {keys}')"));
    h.advance(PAST_GATE);
}

#[test]
fn keys_a_script_feeds_never_edit_the_file_when_the_lookup_ends_without_a_picker() {
    for (command, _) in PICKERS {
        for fed in FED {
            for quit in [false, true] {
                let (mut h, held) = editor();
                feed(&mut h, command, fed, "o t h RET");
                if quit {
                    h.interrupt();
                } else {
                    held.send_replace(Check::Lost);
                }
                h.settle();
                assert_no_picker(&mut h);
                assert_eq!(h.buffer("scratch"), "unsaved", "{command}, {fed:?}, quit: {quit}");
                eval(&mut h, "ned.input.feed('x')");
                h.settle();
                assert_eq!(
                    h.buffer("scratch"),
                    "unsavedx",
                    "{command}, {fed:?}, quit: {quit}"
                );
            }
        }
    }
}

#[test]
fn a_password_asked_during_a_lookup_that_a_script_started_gets_every_key() {
    for (command, picker) in PICKERS {
        for keys in ["", "o t h RET"] {
            let (mut h, held) = editor();
            feed(&mut h, command, FED[0], keys);
            ask(&mut h, PASSWORD);
            h.type_text("hun");
            release(&mut h, &held);
            assert_no_picker(&mut h);
            h.type_text("ter2").keys("RET");
            assert_answered(&mut h, "hunter2");
            assert_picker(&mut h, picker, "");
            assert_eq!(h.buffer("scratch"), "unsaved", "{command}, fed: {keys}");
        }
    }
}

fn focus(frame: FrameId, focused: bool) -> UiMsg {
    UiMsg::Input(InputEvent::Focus { frame, focused })
}

fn two_frames(h: &mut Harness) -> (FrameId, FrameId) {
    let first = h.update(|cx| cx.editor().focused_frame()).expect("a frame");
    eval(h, "ned.spawn(function() ned.command.run('frame.new') end)");
    h.settle();
    let second = h
        .update(|cx| cx.editor().frames.keys().find(|f| *f != first))
        .expect("a second frame");
    h.send(focus(second, false)).send(focus(first, true));
    (first, second)
}

#[test]
fn keys_behind_the_focus_reach_the_lookup_of_the_frame_that_gets_it() {
    // The window that gains the focus can say so before the other one does.
    for gained_first in [false, true] {
        let (mut h, held) = editor();
        let (first, second) = two_frames(&mut h);
        bind(&mut h, "grep.project");
        h.keys("<f5>").advance(PAST_GATE);
        h.send(focus(first, false)).send(focus(second, true));
        h.keys("<f5>").advance(PAST_GATE);
        // Queue focus changes and the query in the same batch.
        let mut moves = [focus(second, false), focus(first, true)];
        if gained_first {
            moves.reverse();
        }
        for msg in moves {
            h.queue(msg);
        }
        h.type_text("oth");
        assert_eq!(h.buffer("scratch"), "unsaved", "gained first: {gained_first}");
        release(&mut h, &held);
        assert_picker(&mut h, "grep", "oth");
        h.keys("C-g");
        assert_eq!(h.buffer("scratch"), "unsaved", "gained first: {gained_first}");
    }
}
