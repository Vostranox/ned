// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Input races on real PTYs.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs and reads the files they write, never on the core"
)]

mod common;

use std::cell::RefCell;
use std::ffi::OsString;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_app::headless::Harness;
use ned_base::BufferId;
use ned_core::command::args::Args;
use ned_core::command::dispatch::{ResolvedCall, run_outermost, run_outermost_with};
use ned_core::command::invocation::InvokeOrigin;
use ned_core::event::{bus::query, kinds::EventKind};
use ned_core::option::OptScope;
use ned_core::option::provenance::Source;
use ned_core::option::store::{self, SetRequest};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdOutcome};
use ned_display::{ClipPersist, ClipRequest, ClipRequests, ClipSelection, KeySeq, TermState, WriteOpts};
use ned_term::manager::{self, Placement, TermKind, TermSpec};
use ned_vt::TerminalBackend;
use tokio::task::LocalSet;

use common::{clipboard_read, hold_clipboard, wait_screen};

const LIMIT: Duration = Duration::from_secs(10);

fn harness() -> Option<Harness> {
    let mut h = common::harness();
    common::engine(&mut h).then_some(h)
}

fn open(h: &mut Harness, name: &str, argv: &[&str]) -> BufferId {
    open_in(h, name, argv, Placement::Popup)
}

fn open_in(h: &mut Harness, name: &str, argv: &[&str], placement: Placement) -> BufferId {
    let spec = TermSpec {
        name: Arc::from(name),
        kind: if argv.is_empty() {
            TermKind::Shell
        } else {
            TermKind::Command
        },
        argv: ned_platform::test_tools::posix_argv(argv),
        cwd: h.fixture().dir().to_path_buf(),
        env: [(OsString::from("PS1"), Some(OsString::from("sh> ")))]
            .into_iter()
            .chain(common::posix_env())
            .collect(),
        placement,
        state: TermState::Char,
        follow: false,
    };
    let b = h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
    h.settle();
    b
}

async fn invoke(core: AsyncCx, name: &str, args: Option<Args>, view: Option<ned_base::ViewId>) -> CmdOutcome {
    run_outermost(&core, resolved(&core, name, args, view)).await
}

fn resolved(core: &AsyncCx, name: &str, args: Option<Args>, view: Option<ned_base::ViewId>) -> ResolvedCall {
    core.read(|r| {
        let ed = r.editor();
        let frame = ed.focused_frame()?;
        Some(ResolvedCall {
            command: ed.reg.commands.id(name)?,
            keys: KeySeq::Keys(std::iter::empty().collect()),
            origin: InvokeOrigin::Lua,
            input: Default::default(),
            args,
            prefix: None,
            shift_translated: false,
            frame,
            view: view.or_else(|| ed.focused_view(frame))?,
            press: None,
        })
    })
    .expect("outside update")
    .expect("the command and a window")
}

fn start_command(h: &mut Harness, name: &'static str, args: Option<Args>) -> Rc<RefCell<Option<CmdOutcome>>> {
    let outcome = Rc::new(RefCell::new(None));
    let result = Rc::clone(&outcome);
    h.run(name, move |core| async move {
        let finished = invoke(core, name, args, None).await;
        result.replace(Some(finished));
    });
    outcome
}

/// The core can be quiet while the command is waiting for real I/O.
fn finish_command(h: &mut Harness, outcome: Rc<RefCell<Option<CmdOutcome>>>) -> CmdOutcome {
    h.wait_for(|_| outcome.borrow().is_some(), LIMIT)
        .expect("the command finished");
    outcome.take().expect("the command outcome")
}

fn command(h: &mut Harness, name: &'static str, args: Option<Args>) -> CmdOutcome {
    let outcome = start_command(h, name, args);
    finish_command(h, outcome)
}

fn selected_buffer(h: &mut Harness) -> BufferId {
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed
            .focused_frame()
            .and_then(|f| ed.focused_view(f))
            .expect("a view");
        ed.views.get(view).expect("the view").buffer
    })
}

fn focus_at_start(h: &mut Harness, buffer: BufferId) {
    h.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let view = ed.view_showing(buffer).expect("the source window");
        ned_core::view::ops::select(ed, view).expect("the source window is selected");
        ed.views.get_mut(view).expect("the source view").sels = ned_text::SelectionSet::new(0);
    });
}

/// Harness timers close toasts while settling, so check `Messages`.
fn notified(h: &mut Harness, text: &str) -> bool {
    h.buffer("Messages").contains(text)
}

fn wait_foreground(h: &mut Harness, b: BufferId, program: &str) -> bool {
    wait_job(h, b, |fg| {
        fg.argv.first().is_some_and(|p| common::program_is(p, program))
    })
}

fn wait_job(h: &mut Harness, b: BufferId, is: impl Fn(&manager::Foreground) -> bool) -> bool {
    let deadline = Instant::now() + LIMIT;
    while Instant::now() < deadline {
        let foreground = h
            .run("foreground", move |core| async move {
                manager::foreground(&core, b).await
            })
            .and_then(Result::ok)
            .flatten();
        if foreground.is_some_and(|fg| is(&fg)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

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

fn region_echoed(term: &ned_term::record::TerminalShared) -> bool {
    term.with_backend(|vt| {
        let mut text = String::new();
        vt.read_plain_rows(0..u32::from(vt.size().rows), true, &mut text)
            .expect("screen");
        text.contains("never-run")
    })
}

#[test]
fn cancelling_a_region_while_the_prompt_is_being_read_sends_no_input() {
    let Some(mut h) = harness() else { return };
    let b = marked_target(&mut h, MARKED_SHELL);
    let shared = h
        .update(|cx| manager::terminal(cx.editor(), b))
        .expect("terminal");
    let caller = ned_base::CancelToken::detached();
    let call = resolved(h.core(), "terminal.send_region", None, None);
    let mut sending = Box::pin(async {
        LocalSet::new()
            .run_until(run_outermost_with(h.core(), call, &caller))
            .await
    });
    let result = h.services_runtime().block_on(async {
        // Keep the prompt read pending while the API caller goes away.
        shared.with_backend(|_| {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(sending.as_mut().poll(&mut cx).is_pending());
            caller.cancel();
        });
        sending.await
    });
    assert!(matches!(result, Err(CmdError::Cancelled)), "{result:?}");
    send_line(&mut h, b, "echo still-here");
    assert!(wait_screen(&mut h, b, "still-here"));
    assert!(!region_echoed(&shared));
}

/// Without job control or prompt marks, only other members of the shell's process group reveal a job.
#[test]
fn an_unmarked_shell_without_job_control_is_busy_while_its_command_runs() {
    if !ned_platform::test_tools::unix_only("process groups: a console shell's command is the inferred job") {
        return;
    }
    let Some(mut h) = harness() else { return };
    let scratch = selected_buffer(&mut h);
    h.update(|cx| {
        cx.edit(scratch)
            .and_then(|mut tx| tx.insert(0, "echo never-run\n"))
            .expect("the line is written");
    });
    let b = open(&mut h, "plain", &["/bin/sh"]);
    set_option(&mut h, "terminal.default_target", Value::Str(Arc::from("plain")));
    assert!(wait_screen(&mut h, b, "sh>"));
    send_line(&mut h, b, "set +m; cat");
    let runs_cat = |fg: &manager::Foreground| {
        fg.members
            .iter()
            .any(|(_, argv, _)| argv.first().is_some_and(|p| common::program_is(p, "cat")))
    };
    assert!(wait_job(&mut h, b, runs_cat), "cat runs in the shell's group");
    focus_at_start(&mut h, scratch);
    let refusal = command(&mut h, "terminal.send_region", None)
        .expect_err("cat would read the region")
        .to_string();
    assert!(refusal.contains("is busy (cat)"), "{refusal}");
    focus_at_start(&mut h, b);
    let kill = start_command(&mut h, "buffer.kill_current", None);
    h.wait_for(
        |h| h.screen().contains("is running cat; kill it?") || kill.borrow().is_some(),
        LIMIT,
    )
    .expect("a question or an answer");
    assert!(
        kill.borrow().is_none(),
        "the busy shell was killed without a question"
    );
    h.keys("n");
    let _ = finish_command(&mut h, kill);
}

/// `set -m` gives external commands their own foreground process group.
const MARKED_SHELL: &str = r#"
    set -m
    prompt() { printf '\033]133;A\007marked> \033]133;B\007'; }
    prompt
    while read -r line; do
      printf '\033]133;C\007'
      eval "$line"
      printf '\033]133;D;%s\007' "$?"
      prompt
    done
"#;

fn marked_target(h: &mut Harness, script: &str) -> BufferId {
    let scratch = selected_buffer(h);
    h.update(|cx| {
        cx.edit(scratch)
            .and_then(|mut tx| tx.insert(0, "echo never-run\n"))
            .expect("the line is written");
    });
    let shell = open(h, "marked", &["/bin/sh", "-c", script]);
    set_option(h, "terminal.default_target", Value::Str(Arc::from("marked")));
    assert!(wait_screen(h, shell, "marked>"), "the shell prompts");
    focus_at_start(h, scratch);
    shell
}

/// Stop at OSC 133 B to simulate a job starting before the reader sees C.
#[test]
fn a_foreground_job_overrides_a_stale_prompt() {
    if !ned_platform::test_tools::unix_only("job control gives sleep its own foreground process group") {
        return;
    }
    let Some(mut h) = harness() else { return };
    let shell = marked_target(
        &mut h,
        r"set -m; printf '\033]133;A\007marked> \033]133;B\007'; sleep 30; :",
    );
    assert!(wait_foreground(&mut h, shell, "sleep"), "the shell runs sleep");
    let terminal = h
        .update(|cx| manager::terminal(cx.editor(), shell))
        .expect("the terminal");
    assert!(terminal.with_backend(|vt| vt.cursor_at_prompt()));
    let refusal = command(&mut h, "terminal.send_region", None)
        .expect_err("the foreground job owns the terminal")
        .to_string();
    assert!(refusal.contains("is busy (sleep)"), "{refusal}");
}

#[test]
fn osc_52_follows_its_policy_and_osc_9_notifies() {
    let Some(mut h) = harness() else { return };
    let b = open(&mut h, "copy", &["/bin/sh"]);
    assert!(wait_screen(&mut h, b, "sh>"), "the shell prompts");
    h.keys("p r i n t f SPC ' \\ 0 3 3 ] 5 2 ; c ; a G k = \\ 0 0 7 ' RET");
    let clipboard = h.core().services().clipboard.clone();
    let deadline = Instant::now() + LIMIT;
    let mut copied = None;
    while Instant::now() < deadline {
        h.settle();
        let text = h
            .services_runtime()
            .block_on(clipboard.read(ClipSelection::Clipboard))
            .ok();
        if text.as_deref() == Some("hi") {
            copied = text;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        copied.as_deref(),
        Some("hi"),
        "an allowed OSC 52 write reaches the clipboard"
    );
    assert!(
        notified(&mut h, "copied 2 B to the clipboard"),
        "{}",
        h.buffer("Messages")
    );

    set_option(&mut h, "terminal.osc52", Value::Str(Arc::from("deny")));
    h.advance(Duration::from_millis(600));
    h.keys("p r i n t f SPC ' \\ 0 3 3 ] 5 2 ; c ; b m 8 = \\ 0 0 7 ' RET");
    h.keys("p r i n t f SPC ' \\ 0 3 3 ] 9 ; b u i l d SPC d o n e \\ 0 0 7 ' RET");
    let deadline = Instant::now() + LIMIT;
    while !notified(&mut h, "build done") && Instant::now() < deadline {
        h.settle();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(notified(&mut h, "build done"), "OSC 9 became a toast");
    let text = h
        .services_runtime()
        .block_on(clipboard.read(ClipSelection::Clipboard))
        .ok();
    assert_eq!(
        text.as_deref(),
        Some("hi"),
        "a denied OSC 52 write changes nothing"
    );
}

#[track_caller]
fn clipboard_write(requests: &ClipRequests) -> (Arc<str>, WriteOpts) {
    let request = requests.try_recv();
    let Some(ClipRequest::Write {
        selection: ClipSelection::Clipboard,
        text,
        opts,
        ..
    }) = request
    else {
        panic!("expected a clipboard write, got {request:?}");
    };
    (text, opts)
}

/// Finish shell startup before the timed clipboard undo read.
fn open_agent(h: &mut Harness) -> BufferId {
    let script =
        r#"printf ready; read trigger; printf '\033]52;c;YWdlbnQ=\007'; read line; echo "got[$line]""#;
    let b = open(h, "agent", &["/bin/sh", "-c", script]);
    assert!(wait_screen(h, b, "ready"));
    b
}

fn agent_copy(h: &mut Harness, b: BufferId, requests: &ClipRequests, previous: &str) {
    send_line(h, b, "copy");
    h.wait_for(
        |h| {
            h.core()
                .read(|r| r.editor().kill.current().map(ned_core::kill::KillEntry::joined))
                .expect("outside update")
                .as_deref()
                == Some("agent")
        },
        LIMIT,
    )
    .expect("the OSC 52 copy reached the ring");
    let undo = clipboard_read(requests, ClipSelection::Clipboard);
    assert_eq!(&*clipboard_write(requests).0, "agent");
    undo.send(Ok(previous.to_owned())).expect("undo read");
    h.wait_for(|h| h.buffer("Messages").contains("copied 5 B"), LIMIT)
        .expect("notification");
}

#[test]
fn osc_52_undo_keeps_masked_text_out_of_the_ring_and_its_picker() {
    let Some(mut h) = harness() else { return };
    let scratch = selected_buffer(&mut h);
    let b = open_agent(&mut h);
    let requests = hold_clipboard(&mut h);
    set_option(&mut h, "clipboard.persist", Value::Str("never".into()));
    let masked = WriteOpts {
        exclude_from_history: true,
        persist: ClipPersist::Never,
    };
    h.update(|cx| {
        ned_core::clipboard::write_selection(cx, ClipSelection::Clipboard, "secret".into(), masked)
    });
    let original = clipboard_write(&requests);
    assert_eq!(original.1, masked);
    set_option(&mut h, "clipboard.persist", Value::Str("always".into()));
    agent_copy(&mut h, b, &requests, &original.0);
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed.view_showing(scratch).expect("scratch window");
        ned_core::view::ops::select(ed, view).expect("selected");
    });
    h.record_screens();
    let action = start_command(&mut h, "notify.act", None);
    h.keys("u n d o RET");
    finish_command(&mut h, action).expect("undo the copy");
    let restored = clipboard_write(&requests);
    assert_eq!(restored, original);
    let picker = start_command(&mut h, "edit.yank_pop", None);
    clipboard_read(&requests, ClipSelection::Clipboard)
        .send(Ok(restored.0.to_string()))
        .expect("picker read");
    h.wait_for(|h| h.screen().contains("Yank from kill-ring"), LIMIT)
        .expect("picker");
    assert!(h.screens().iter().all(|frame| !frame.contains("secret")));
    assert_eq!(h.update(|cx| cx.editor().kill.len()), 1);
    h.keys("C-g");
    assert!(matches!(finish_command(&mut h, picker), Err(CmdError::Quit)));
}

fn send_line(h: &mut Harness, buffer: BufferId, line: &str) {
    h.update(|cx| manager::send(cx, buffer, manager::TermInput::Text(format!("{line}\r").into())))
        .expect("the terminal accepts input");
}

#[test]
fn an_osc_52_copy_cancels_a_pending_paste_instead_of_sending_the_new_kill() {
    let Some(mut h) = harness() else { return };
    let b = open_agent(&mut h);
    let requests = hold_clipboard(&mut h);
    h.keys("M-x terminal.copy_mode RET M-x clipboard.paste RET");
    let paste = clipboard_read(&requests, ClipSelection::Clipboard);
    agent_copy(&mut h, b, &requests, "original");
    paste.send(Ok("original".into())).expect("paste pending");
    h.wait_for(|h| h.core().activity().gate_open, LIMIT)
        .expect("paste ended");
    send_line(&mut h, b, "x");
    assert!(wait_screen(&mut h, b, "got["), "program received the line");
    assert!(h.screen().contains("got[x]"), "{}", h.screen());
    assert!(h.buffer("Messages").contains("Clipboard changed"));
}

/// `run_outermost` spawns the command. Give each paste its own task set so the harness can
/// drive a real process exit and restart without polling the paste's clipboard timeout.
fn pending_paste(h: &Harness) -> impl Future<Output = CmdOutcome> + use<> {
    let command = invoke(h.core().clone(), "clipboard.paste", None, None);
    let mut paste = Box::pin(async move { LocalSet::new().run_until(command).await });
    h.services_runtime().block_on(async {
        assert!(futures_util::poll!(&mut paste).is_pending());
    });
    paste
}

fn finish_paste(h: &mut Harness, paste: impl Future<Output = CmdOutcome>) -> CmdOutcome {
    let outcome = h
        .services_runtime()
        .block_on(async { tokio::time::timeout(LIMIT, paste).await })
        .expect("the paste finished");
    h.settle();
    outcome
}

#[test]
fn a_paste_cannot_join_a_region_waiting_for_enter() {
    let Some(mut h) = harness() else { return };
    let b = marked_target(
        &mut h,
        r#"
        printf '\033]133;A\007marked> \033]133;B\007'
        while read -r line; do echo "got[$line]"; done
    "#,
    );
    let shared = h
        .update(|cx| manager::terminal(cx.editor(), b))
        .expect("terminal");
    let requests = hold_clipboard(&mut h);
    // Keep the command's Enter timer stopped while the PTY echoes the paste.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("timer");
    let send = invoke(h.core().clone(), "terminal.send_region", None, None);
    let sending = RefCell::new(Box::pin(async move { LocalSet::new().run_until(send).await }));
    h.wait_for(
        |_| {
            let _entered = rt.enter();
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(sending.borrow_mut().as_mut().poll(&mut cx).is_pending());
            region_echoed(&shared)
        },
        LIMIT,
    )
    .expect("the first paste reached the terminal");
    focus_at_start(&mut h, b);
    let paste = start_command(&mut h, "terminal.paste_clipboard", None);
    assert!(requests.try_recv().is_none());
    rt.block_on(sending.into_inner()).expect("the region was sent");
    assert_eq!(common::state(&mut h, b), Some(TermState::Char));
    clipboard_read(&requests, ClipSelection::Clipboard)
        .send(Ok("next".into()))
        .expect("second paste");
    finish_command(&mut h, paste).expect("paste");
    send_line(&mut h, b, "");
    assert!(wait_screen(&mut h, b, "got[next]"));
}

#[test]
fn a_timed_out_clipboard_paste_leaves_the_typing_as_a_draft() {
    let Some(mut h) = harness() else { return };
    let script = r#"printf ready; read line; echo "got[$line]""#;
    let b = open(&mut h, "paste", &["/bin/sh", "-c", script]);
    assert!(wait_screen(&mut h, b, "ready"));
    let requests = hold_clipboard(&mut h);
    let paste = start_command(&mut h, "terminal.paste_clipboard", None);
    let read = clipboard_read(&requests, ClipSelection::Clipboard);
    h.keys("a RET");
    read.send(Err(ned_display::ClipError::Timeout))
        .expect("paste pending");
    assert!(matches!(finish_command(&mut h, paste), Err(CmdError::User(_))));
    send_line(&mut h, b, "b");
    assert!(wait_screen(&mut h, b, "got[ab]"), "{}", h.screen());
}

#[test]
fn quitting_a_paste_with_the_reply_ready_releases_only_the_typing() {
    let Some(mut h) = harness() else { return };
    let script = r#"printf ready; read line; echo "got[$line]""#;
    let b = open(&mut h, "paste", &["/bin/sh", "-c", script]);
    assert!(wait_screen(&mut h, b, "ready"));
    let requests = hold_clipboard(&mut h);
    for (name, key) in [("terminal.paste_clipboard", "a"), ("clipboard.paste", "b")] {
        let paste = start_command(&mut h, name, None);
        let read = clipboard_read(&requests, ClipSelection::Clipboard);
        h.keys(key);
        // Quit and the reply are both ready on the next poll.
        h.core().services().interrupt.quit.bump();
        read.send(Ok("cancelled\n".into())).expect("paste pending");
        let outcome = finish_command(&mut h, paste);
        assert!(matches!(outcome, Err(CmdError::Quit)), "{name}: {outcome:?}");
    }
    h.keys("RET");
    assert!(wait_screen(&mut h, b, "got[ab]"), "{}", h.screen());
}

#[test]
fn a_pending_paste_cannot_reach_a_restarted_terminal_or_end_its_write_sequence() {
    let Some(mut h) = harness() else { return };
    let script = r#"printf ready; read line; echo "got[$line]""#;
    let b = open(&mut h, "paste", &["/bin/sh", "-c", script]);
    assert!(wait_screen(&mut h, b, "ready"));
    let requests = hold_clipboard(&mut h);
    let first = pending_paste(&h);
    let old = clipboard_read(&requests, ClipSelection::Clipboard);
    send_line(&mut h, b, "exit");
    h.wait_for(
        |h| {
            h.core()
                .read(|r| manager::state(r.editor(), b) == Some(TermState::Exited))
                .expect("state")
        },
        LIMIT,
    )
    .expect("the first program exited");
    command(&mut h, "terminal.restart", None).expect("restart the terminal");
    assert!(wait_screen(&mut h, b, "ready"));
    let second = pending_paste(&h);
    let new = clipboard_read(&requests, ClipSelection::Clipboard);
    old.send(Ok("old".into())).expect("first paste pending");
    assert!(matches!(finish_paste(&mut h, first), Err(CmdError::Cancelled)));
    assert!(
        h.update(|cx| cx.editor().kill.is_empty()),
        "the cancelled paste must not add the old text to the kill ring"
    );
    h.keys("x");
    new.send(Ok("new".into())).expect("second paste pending");
    finish_paste(&mut h, second).expect("paste into the restarted terminal");
    h.keys("RET");
    assert!(wait_screen(&mut h, b, "got["), "program received the line");
    assert!(h.screen().contains("got[newx]"), "{}", h.screen());
}

#[test]
fn a_kill_answer_applies_only_to_the_program_in_the_question() {
    let Some(mut h) = harness() else { return };
    let b = open(
        &mut h,
        "running",
        &["/bin/sh", "-c", "echo ready; read line; echo got-$line"],
    );
    assert!(wait_screen(&mut h, b, "ready"));
    let kill = start_command(&mut h, "buffer.kill_current", None);
    h.wait_for(|h| h.screen().contains("kill it?"), LIMIT)
        .expect("kill query");
    send_line(&mut h, b, "old");
    h.wait_for(
        |h| {
            h.core()
                .read(|r| manager::state(r.editor(), b) == Some(TermState::Exited))
                .expect("editor")
        },
        LIMIT,
    )
    .expect("the first program exited");
    let view = h
        .update(|cx| cx.editor().view_showing(b))
        .expect("terminal window");
    h.run("restart", move |core| async move {
        invoke(core, "terminal.restart", None, Some(view))
            .await
            .expect("restart");
    });
    assert!(wait_screen(&mut h, b, "ready"));
    h.keys("y");
    let _ = finish_command(&mut h, kill);
    assert_eq!(common::state(&mut h, b), Some(TermState::Char));
    send_line(&mut h, b, "new");
    assert!(wait_screen(&mut h, b, "got-new"));
}

/// A yes covers only the programs named in the question, even if their terminals are reused.
#[test]
fn quitting_asks_again_about_a_program_started_while_the_question_waited() {
    let Some(mut h) = harness() else { return };
    let one = open(&mut h, "one", &["/bin/sh", "-c", "echo ready; sleep 60"]);
    assert!(wait_screen(&mut h, one, "ready"));
    let answered = Rc::new(std::cell::Cell::new(None));
    let done = Rc::clone(&answered);
    h.run("exit query", |core| async move {
        let asked = query(&core, EventKind::ExitQuery, None, Vec::new()).await;
        done.set(Some(asked.is_ok()));
    });
    assert!(h.screen().contains("1 terminal has a running"), "{}", h.screen());
    open_in(&mut h, "two", &["sleep", "60"], Placement::Hidden);
    h.keys("y").settle();
    assert_eq!(answered.get(), None, "nobody was asked about the second program");
    assert!(h.screen().contains("2 terminals have running"), "{}", h.screen());
    let window = h.update(|cx| cx.editor().view_showing(one));
    h.update(|cx| manager::terminal(cx.editor(), one))
        .and_then(|t| t.job_handle().cloned())
        .expect("the first job")
        .terminate();
    h.wait_for(
        |h| {
            h.core()
                .read(|r| manager::state(r.editor(), one) == Some(TermState::Exited))
                .expect("editor")
        },
        LIMIT,
    )
    .expect("the first program ended");
    h.run("restart", move |core| async move {
        invoke(core, "terminal.restart", None, window)
            .await
            .expect("restart");
    });
    h.keys("y").settle();
    assert_eq!(answered.get(), None, "the restarted program is another one");
    h.keys("y").settle();
    assert_eq!(answered.get(), Some(true), "each running program was asked about");
}

#[test]
fn a_key_quoted_before_a_restart_never_reaches_the_next_program() {
    let Some(mut h) = harness() else { return };
    let b = open(
        &mut h,
        "quoted",
        &["/bin/sh", "-c", r#"echo ready; read line; echo "got[$line]""#],
    );
    assert!(wait_screen(&mut h, b, "ready"));
    let quoted = start_command(&mut h, "terminal.send_quoted", None);
    h.wait_for(|h| h.screen().contains("Send key"), LIMIT)
        .expect("waiting for a key");
    send_line(&mut h, b, "exit");
    h.wait_for(
        |h| {
            h.core()
                .read(|r| manager::state(r.editor(), b) == Some(TermState::Exited))
                .expect("state")
        },
        LIMIT,
    )
    .expect("the first program exited");
    // The key prompt has focus. Address the program's own window, as a script can.
    let view = h
        .update(|cx| cx.editor().view_showing(b))
        .expect("terminal window");
    h.run("restart", move |core| async move {
        invoke(core, "terminal.restart", None, Some(view))
            .await
            .expect("restart");
    });
    assert!(wait_screen(&mut h, b, "ready"));
    h.keys("x");
    assert!(matches!(finish_command(&mut h, quoted), Err(CmdError::Cancelled)));
    send_line(&mut h, b, "new");
    assert!(wait_screen(&mut h, b, "got[new]"));
}
