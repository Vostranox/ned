// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A prompt, approval or reply belongs to one session and one turn.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs, never on the core"
)]

mod detect {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ned_agents::hub::{self, AgentSpec, StateReport};
    use ned_agents::session::{AgentState, StateSource, Surface};
    use ned_agents::{api, detect};
    use ned_app::headless::{Harness, HarnessOpts, ext};
    use ned_base::SessionId;
    use ned_core::option::store::{self, SetRequest};
    use ned_core::option::{OptScope, Source};
    use ned_core::value::Value;
    use ned_term::manager::{self, Placement, TermInput, TermKind, TermSpec};

    const LIMIT: Duration = Duration::from_secs(20);

    fn harness() -> Harness {
        Harness::new(HarnessOpts {
            services: ext::services("term"),
            ..HarnessOpts::default()
        })
        .expect("a harness")
    }

    #[test]
    fn an_idle_list_updates_its_ages() {
        let mut h = harness();
        h.update(|cx| hub::register_external(cx, "claude", "outside", None));
        h.keys("M-x agents.list RET");
        assert!(h.buffer("agents").contains("0s"));
        h.advance(Duration::from_secs(600));
        assert!(h.buffer("agents").contains("10m"));
    }

    /// Waits until terminal `shared` shows `text`, while the editor stands still.
    fn drawn(shared: &ned_term::record::TerminalShared, text: &str) {
        let started = Instant::now();
        loop {
            let screen = detect::read_screen(shared).unwrap_or_default();
            if screen.contains(text) {
                return;
            }
            assert!(started.elapsed() < LIMIT, "never showed {text:?}:\n{screen}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The terminal draws in real time while the harness controls the editor clock.
    fn shows(h: &mut Harness, id: SessionId, text: &str) {
        let b = match h
            .update(|cx| hub::session(cx.editor(), id))
            .unwrap_or_else(|| panic!("no session {id:?}: {}", h.buffer("Messages")))
            .surface
        {
            Surface::Terminal(b) => b,
            other => panic!("a terminal session, not {other:?}"),
        };
        let shared = h
            .update(|cx| manager::terminal(cx.editor(), b))
            .expect("a terminal");
        let started = Instant::now();
        while !detect::read_screen(&shared).unwrap_or_default().contains(text) {
            assert!(
                started.elapsed() < LIMIT,
                "the screen never showed {text:?}:\n{}",
                h.screen()
            );
            h.settle();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn state(h: &mut Harness, id: SessionId) -> Option<AgentState> {
        h.update(|cx| hub::session(cx.editor(), id).map(|s| s.state))
    }

    /// Advance the manual clock so detection's grace periods can expire.
    fn reach(h: &mut Harness, id: SessionId, want: Option<AgentState>) {
        let started = Instant::now();
        while state(h, id) != want {
            assert!(
                started.elapsed() < LIMIT,
                "session {id:?} never showed {want:?}: it shows {:?}; screen:\n{}",
                state(h, id),
                h.screen()
            );
            h.advance(Duration::from_millis(250));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn an_approved_method_cannot_follow_a_reused_name() {
        use ned_api::methods::{MethodCx, MethodTable, encode};
        use ned_api::server::policy::{Caller, CallerClass};
        use ned_base::{CallerId, CancelToken, WireId};
        use ned_rpc::Offload;

        let mut h = harness();
        let dir = h.fixture().dir().to_path_buf();
        let first = sleeper(&mut h, &dir);
        let other = sleeper(&mut h, &dir);
        h.update(|cx| api::rename(cx, first, "draft")).expect("named");
        let methods = h.update(|cx| MethodTable::of(cx.editor()));
        let method = methods.get("agent.rename").expect("method").clone();
        h.run("agent.rename", move |core| async move {
            let cx = MethodCx {
                caller: Caller {
                    id: CallerId::default(),
                    class: CallerClass::Agent,
                    session: None,
                    pid: None,
                    profile: "agent".into(),
                },
                view: Arc::default(),
                core: core.services().core.clone(),
                cancel: CancelToken::detached(),
                offload: Offload::inline(),
            };
            let mut params =
                Some(encode(&serde_json::json!({"session":"draft", "name":"review"})).expect("params"));
            let question = method
                .agent_check(cx.clone(), &mut params)
                .await
                .expect("checked")
                .expect("asks");
            assert!(question.name.contains(&format!("session {}", first.to_wire())));
            core.update(|cx| {
                api::rename(cx, first, "notes").expect("moved");
                api::rename(cx, other, "draft").expect("reused");
            })
            .expect("editor");
            method.call(cx, params).await.expect("approved call");
        })
        .expect("completed");
        h.update(|cx| {
            assert_eq!(
                api::resolve(cx.editor(), &api::SessionRef::Name("review".into())),
                Some(first)
            );
            assert_eq!(
                api::resolve(cx.editor(), &api::SessionRef::Name("draft".into())),
                Some(other)
            );
        });
    }

    /// `sleep` draws nothing, so only reports can change the detected state.
    fn sleeper(h: &mut Harness, cwd: &Path) -> SessionId {
        let spec = AgentSpec {
            kind: Arc::from("claude"),
            argv: ned_platform::test_tools::posix_argv(&["sleep", "600"]),
            cwd: cwd.to_path_buf(),
            project: None,
            placement: Placement::Hidden,
        };
        h.update(|cx| hub::start(cx, spec)).expect("started")
    }

    const REPLAY_ARGS: [&str; 4] = [
        "--ignored",
        "--exact",
        "detect::replay_terminal_screens",
        "--nocapture",
    ];

    /// Raw output, for programs that keep earlier rows or redraw in parts.
    fn output(dir: &Path, frames: &[&str]) {
        std::fs::write(
            dir.join("turn-screens.json"),
            serde_json::to_vec(frames).expect("frames"),
        )
        .expect("recording");
    }

    fn replayed(h: &mut Harness, kind: &str) -> SessionId {
        let program = std::env::current_exe().expect("fixture executable");
        let spec = AgentSpec {
            kind: Arc::from(kind),
            cwd: h.fixture().dir().to_owned(),
            argv: std::iter::once(program.into_os_string())
                .chain(REPLAY_ARGS.map(OsString::from))
                .collect(),
            project: None,
            placement: Placement::Hidden,
        };
        let id = h.update(|cx| hub::start(cx, spec)).expect(kind);
        shows(h, id, "#drawn");
        id
    }

    fn reply_in_notes(h: &mut Harness) -> (String, String) {
        show_notes(h);
        h.keys("M-x agents.insert_reply RET");
        h.settle();
        let shown = (h.buffer("notes"), h.echo().unwrap_or_default());
        h.update(|cx| {
            let b = cx.editor().buffers.by_name("notes").expect("notes");
            cx.editor().kill_buffer(b);
        });
        shown
    }

    fn show_notes(h: &mut Harness) {
        h.update(|cx| {
            let ed = cx.editor();
            let notes = ed.create_buffer(ned_core::buffer::BufferSpec::scratch("notes"));
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            ed.show_buffer(view, notes);
        });
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Meanwhile {
        Nothing,
        /// The terminal shows its next frame, after the read and before the insertion.
        NextFrame,
        /// The same terminal switches to a different Claude session.
        NativeSession,
        /// Claude's `Stop` hook supplies a newer reply while the transcript is being read.
        Stop(&'static str),
        Edit,
        Motion,
        Selection,
        NewTurn,
        Exit,
        Quit,
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn insert_reply_inserts_nothing_after_a_change_while_the_reply_was_read() {
        let mut h = harness();
        let dir = h.fixture().dir().to_owned();
        let idle = "\r\n✦ The answer.\r\n\r\n──────\r\n >   Type\r\n#drawn";
        let works = "\r\n > more\r\n⠏ Thinking... (esc to cancel, 3s)\r\n#next";
        for (meanwhile, next, after) in [
            (Meanwhile::Nothing, "", "one\ntwo\nThe answer."),
            (Meanwhile::NextFrame, works, "one\ntwo\n"),
            (Meanwhile::NextFrame, "#next", "one\ntwo\nThe answer."),
            (Meanwhile::Edit, "", "zero\none\ntwo\n"),
            (Meanwhile::Motion, "", "one\ntwo\n"),
            (Meanwhile::Selection, "", "one\ntwo\n"),
            (Meanwhile::NewTurn, "", "one\ntwo\n"),
            (Meanwhile::Exit, "", "one\ntwo\n"),
            (Meanwhile::Quit, "", "one\ntwo\n"),
        ] {
            output(&dir, &[idle, next, ""]);
            let id = replayed(&mut h, "gemini");
            show_notes(&mut h);
            h.type_text("one\ntwo\n").settle();
            let done = insert_while(&mut h, id, meanwhile);
            assert_eq!(h.buffer("notes"), after, "{meanwhile:?}: {done:?}");
            assert_eq!(done.is_ok(), after.ends_with("The answer."), "{meanwhile:?}");
            if matches!(
                meanwhile,
                Meanwhile::Edit | Meanwhile::Motion | Meanwhile::Selection | Meanwhile::NewTurn
            ) {
                assert!(matches!(done, Err(ned_core::CmdError::Cancelled)), "{done:?}");
            }
            h.update(|cx| {
                let ed = cx.editor();
                let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
                let b = ed.buffers.by_name("notes").expect("notes");
                ed.flush(b);
                let head = ed.views[view].sels.primary().head;
                let place = if meanwhile == Meanwhile::Motion {
                    0
                } else {
                    after.len()
                };
                assert_eq!(head, place, "{meanwhile:?}");
                ed.kill_buffer(b);
                let _already = hub::kill(cx, id);
            });
            reach(&mut h, id, None);
        }
    }

    fn write_transcript(h: &mut Harness, name: &str, reply: &str) {
        let transcripts = h
            .update(|cx| {
                let dirs = cx
                    .editor()
                    .ext
                    .get::<ned_platform::dirs::Dirs>()
                    .expect("directories");
                dirs.data().join("claude")
            })
            .join("projects/proj");
        std::fs::create_dir_all(&transcripts).expect("transcripts");
        let line = serde_json::json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": reply}]},
        });
        std::fs::write(transcripts.join(format!("{name}.jsonl")), format!("{line}\n")).expect("a transcript");
    }

    fn write_transcripts(h: &mut Harness) {
        for name in ["first", "second"] {
            write_transcript(h, name, &format!("From the {name}."));
        }
    }

    fn claude_with_transcripts(h: &mut Harness) -> SessionId {
        write_transcripts(h);
        output(h.fixture().dir(), &["❯ \r\n#drawn"]);
        let id = replayed(h, "claude");
        h.update(|cx| hub::link_native(cx, id, "first"));
        id
    }

    #[test]
    fn insert_reply_needs_the_whole_matching_answer_when_a_hook_is_cut_short() {
        use ned_api_proto::methods::{hook_reply, hook_reply_hash};
        use serde_json::json;

        let body = "a long reply\n".repeat(24_000);
        let full = format!("{body}end");
        for payload in [
            json!({
                "last_assistant_message": hook_reply(&full),
                "truncated_reply_hash": hook_reply_hash(&full),
            }),
            json!({"last_assistant_message": full}),
        ] {
            let mut h = harness();
            let id = h.update(|cx| hub::register_external(cx, "claude", "long", None));
            h.run(
                "Stop",
                move |core| async move { stop_hook(&core, id, payload).await },
            )
            .expect("hook delivered");
            for transcript in [None, Some(format!("{body}old"))] {
                if let Some(stale) = transcript {
                    write_transcript(&mut h, "long", &stale);
                }
                let (text, echo) = reply_in_notes(&mut h);
                assert!(text.is_empty());
                assert!(echo.contains("full Claude reply is unavailable"), "{echo}");
            }
            write_transcript(&mut h, "long", &full);
            let (text, _) = reply_in_notes(&mut h);
            assert_eq!(text.len(), full.len());
            assert!(text == full);
        }
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn the_live_panel_copies_only_the_reply_of_the_session_it_was_asked_for() {
        let mut h = harness();
        let id = claude_with_transcripts(&mut h);
        h.keys("M-x live.side RET");
        h.keys("M-x live.next_group RET");
        h.settle();
        let copied =
            |h: &mut Harness| h.update(|cx| cx.editor().kill.current().map(|kill| kill.joined().to_string()));
        for (meanwhile, want) in [
            (Meanwhile::Nothing, "From the first."),
            (Meanwhile::NewTurn, "From the first."),
            (Meanwhile::NativeSession, "From the first."),
            (Meanwhile::Nothing, "From the second."),
            (Meanwhile::Stop("Newer."), "Newer."),
        ] {
            let done = run_while(&mut h, "live.copy_output", id, meanwhile);
            assert_eq!(copied(&mut h).as_deref(), Some(want), "{meanwhile:?}: {done:?}");
            let refused = matches!(meanwhile, Meanwhile::NewTurn | Meanwhile::NativeSession);
            assert_eq!(done.is_err(), refused, "{meanwhile:?}: {done:?}");
        }
        // Even without a transcript the fallback still belongs to the same turn.
        h.update(|cx| hub::link_native(cx, id, "missing"));
        let done = run_while(&mut h, "live.copy_output", id, Meanwhile::NewTurn);
        assert!(matches!(done, Err(ned_core::CmdError::Cancelled)), "{done:?}");
        assert_eq!(copied(&mut h).as_deref(), Some("Newer."));
        let done = run_while(&mut h, "live.copy_output", id, Meanwhile::Stop("Only the hook."));
        assert!(done.is_ok(), "{done:?}");
        assert_eq!(copied(&mut h).as_deref(), Some("Only the hook."));
        h.update(|cx| hub::kill(cx, id)).expect("killed");
        reach(&mut h, id, None);
    }

    fn insert_while(
        h: &mut Harness,
        id: SessionId,
        meanwhile: Meanwhile,
    ) -> ned_core::command::def::CmdOutcome {
        run_while(h, "agents.insert_reply", id, meanwhile)
    }

    fn run_while(
        h: &mut Harness,
        command: &'static str,
        id: SessionId,
        meanwhile: Meanwhile,
    ) -> ned_core::command::def::CmdOutcome {
        let done = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = std::rc::Rc::clone(&done);
        let _waits_for_the_clock = h.run("run while it changes", move |core| async move {
            *slot.borrow_mut() = Some(run_changed(core, command, id, meanwhile).await);
        });
        h.settle();
        done.take().expect("the command ended")
    }

    async fn stop_hook(core: &ned_core::AsyncCx, id: SessionId, payload: serde_json::Value) {
        use ned_api::methods::{MethodCx, MethodTable, encode};
        use ned_api::server::policy::{Caller, CallerClass};
        let methods = core
            .update(|cx| MethodTable::of(cx.editor()))
            .expect("on the core");
        let cx = MethodCx {
            caller: Caller {
                id: ned_base::CallerId::default(),
                class: CallerClass::Agent,
                session: Some(id),
                pid: None,
                profile: "agent".into(),
            },
            view: Arc::default(),
            core: core.services().core.clone(),
            cancel: ned_base::CancelToken::detached(),
            offload: ned_rpc::Offload::inline(),
        };
        let params = serde_json::json!({
            "agent": "claude",
            "event": "Stop",
            "payload": payload,
        });
        let method = methods.get("agent.hook").expect("the method").clone();
        method
            .call(cx, Some(encode(&params).expect("params")))
            .await
            .expect("the hook is served");
    }

    async fn run_changed(
        core: ned_core::AsyncCx,
        command: &'static str,
        id: SessionId,
        meanwhile: Meanwhile,
    ) -> ned_core::command::def::CmdOutcome {
        use ned_base::{CancelToken, Prio};
        use ned_core::command::dispatch::{ResolvedCall, run_outermost_with};
        // Hold each I/O worker so the read queues behind them.
        let services = core.services().clone();
        let held: Vec<_> = (0..ned_base::PoolConfig::small().io_workers)
            .map(|_| {
                let (resume, held) = std::sync::mpsc::channel::<()>();
                let job = services.cpu.run(Prio::Io, CancelToken::never(), move |_| {
                    let _released = held.recv_timeout(LIMIT);
                });
                (resume, job)
            })
            .collect();
        let (call, view, notes) = core
            .read(|r| {
                let ed = r.editor();
                let frame = ed.focused_frame().expect("frame");
                let view = ed.focused_view(frame).expect("view");
                let call = ResolvedCall {
                    command: ed.reg.commands.id(command).expect("the command"),
                    keys: ned_display::KeySeq::Keys(Default::default()),
                    origin: ned_core::command::InvokeOrigin::Key,
                    input: ned_display::InputOrigin::Interactive,
                    args: None,
                    prefix: None,
                    shift_translated: false,
                    frame,
                    view,
                    press: None,
                };
                (call, view, ed.views[view].buffer)
            })
            .expect("on the core");
        let cancel = CancelToken::detached();
        let command = run_outermost_with(&core, call, &cancel);
        let change = async {
            let started = Instant::now();
            while services.cpu.in_flight() <= held.len() {
                assert!(started.elapsed() < LIMIT, "the read never started");
                core.idle().await;
            }
            if let Meanwhile::Stop(reply) = meanwhile {
                stop_hook(&core, id, serde_json::json!({"last_assistant_message": reply})).await;
            }
            core.update(|cx| match meanwhile {
                Meanwhile::Nothing | Meanwhile::NextFrame | Meanwhile::Stop(_) => {}
                Meanwhile::NativeSession => hub::link_native(cx, id, "second"),
                Meanwhile::Edit => {
                    cx.edit(notes)
                        .and_then(|mut tx| tx.insert(0, "zero\n"))
                        .expect("edited");
                    cx.editor().flush(notes);
                }
                Meanwhile::Motion => {
                    let view = cx.editor().views.get_mut(view).expect("view");
                    view.sels = ned_text::SelectionSet::new(0);
                }
                Meanwhile::Selection => {
                    let ed = cx.editor();
                    ed.flush(notes);
                    let sels = &mut ed.views.get_mut(view).expect("view").sels;
                    let mut sel = *sels.primary();
                    sel.mark = Some(0);
                    sels.set(sels.primary_index(), sel);
                }
                Meanwhile::NewTurn => {
                    let report = StateReport {
                        session: id,
                        source: StateSource::Hooks,
                        state: AgentState::Working,
                        reason: None,
                    };
                    hub::report(cx, report).expect("reported");
                }
                Meanwhile::Exit => hub::kill(cx, id).expect("killed"),
                Meanwhile::Quit => cancel.cancel(),
            })
            .expect("on the core");
            if meanwhile == Meanwhile::Exit {
                while core
                    .read(|r| hub::session(r.editor(), id).is_some())
                    .expect("on the core")
                {
                    core.idle().await;
                }
            }
            drop(held);
            if meanwhile == Meanwhile::NextFrame {
                // The core stays busy here, so the command cannot take what was read before the frame came.
                let started = Instant::now();
                while services.cpu.in_flight() > 0 {
                    assert!(started.elapsed() < LIMIT, "the read never ended");
                    std::thread::sleep(Duration::from_millis(1));
                }
                let shared = core
                    .update(|cx| {
                        let Surface::Terminal(b) = hub::session(cx.editor(), id).expect("a session").surface
                        else {
                            panic!("a terminal session");
                        };
                        manager::send(cx, b, TermInput::Text(Arc::from("\r"))).expect("typed");
                        manager::terminal(cx.editor(), b).expect("a terminal")
                    })
                    .expect("on the core");
                drawn(&shared, "#next");
            }
        };
        futures_util::future::join(command, change).await.0
    }

    /// A copy of this test executable whose name the detector recognizes.
    fn agent_program(dir: &Path, name: &str) -> PathBuf {
        let binary = std::env::current_exe().expect("test executable");
        let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        std::fs::hard_link(&binary, &path)
            .or_else(|_| std::fs::copy(&binary, &path).map(drop))
            .expect("fixture executable");
        path
    }

    fn agent_line(dir: &Path, name: &str) -> String {
        let path = agent_program(dir, name);
        let program = path.file_name().expect("the program").to_string_lossy();
        format!("./{program} {}", REPLAY_ARGS.join(" "))
    }

    /// Disable shell integration so command marks cannot give away the process change.
    fn shell(h: &mut Harness) -> ned_base::BufferId {
        set_global(h, "terminal.shell_integration", Value::Bool(false));
        let spec = TermSpec {
            name: Arc::from("host"),
            kind: TermKind::Shell,
            argv: ned_platform::test_tools::interactive_shell(),
            cwd: h.fixture().dir().to_owned(),
            env: vec![],
            placement: Placement::Hidden,
            state: ned_display::TermState::Char,
            follow: false,
        };
        h.update(|cx| manager::spawn(cx, spec)).expect("a terminal")
    }

    fn enter(h: &mut Harness, b: ned_base::BufferId, line: &str) {
        h.update(|cx| manager::send(cx, b, TermInput::Text(Arc::from(format!("{line}\r")))))
            .expect("typed");
    }

    fn found(h: &mut Harness, b: ned_base::BufferId, shown: &str) -> SessionId {
        let started = Instant::now();
        loop {
            if let Some(id) = h.update(|cx| hub::session_in(cx.editor(), b)) {
                shows(h, id, shown);
                return id;
            }
            assert!(started.elapsed() < LIMIT, "never identified:\n{}", h.screen());
            h.advance(Duration::from_millis(250));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    const OLD: &str = "\r\n✦ An old answer.\r\n\r\n──────\r\n >   Type\r\n#old";

    const FRESH: &str = "\r\n──────\r\n >   Type\r\n#fresh";

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_replacement_in_a_shell_receives_neither_the_delayed_enter_nor_a_new_prompt() {
        let mut h = harness();
        let dir = h.fixture().dir().to_owned();
        let agent = agent_line(&dir, "codex");
        let b = shell(&mut h);
        output(&dir, &[OLD]);
        enter(&mut h, b, &format!("{agent}; {agent}"));
        let id = found(&mut h, b, "#old");
        let shared = h
            .update(|cx| manager::terminal(cx.editor(), b))
            .expect("terminal");
        let (done, results) = std::sync::mpsc::channel();
        let first = done.clone();
        h.run("prompt", move |core| async move {
            let _ = first.send(api::prompt(&core, id, "sent to the first", None).await);
        });
        h.wait_for(
            |_| detect::read_screen(&shared).is_ok_and(|s| s.contains("sent to the first")),
            LIMIT,
        )
        .expect("the first paste echoed");

        // Finish the first program before the clock reaches the scheduled Enter.
        output(&dir, &[FRESH]);
        enter(&mut h, b, "");
        drawn(&shared, "#fresh");
        assert_eq!(h.update(|cx| hub::session_in(cx.editor(), b)), Some(id));
        h.advance(api::SUBMIT_DELAY);
        let refused = |h: &mut Harness| {
            h.wait_for(
                |_| match results.try_recv() {
                    Ok(result) => {
                        assert!(matches!(result, Err(api::AgentError::NotRunning)), "{result:?}");
                        true
                    }
                    Err(_) => false,
                },
                LIMIT,
            )
            .expect("the stale session was refused");
        };
        refused(&mut h);
        h.run("stale prompt", move |core| async move {
            let _ = done.send(api::prompt(&core, id, "stale", None).await);
        });
        refused(&mut h);
        assert!(!detect::read_screen(&shared).expect("screen").contains("stale"));
        h.update(|cx| cx.editor().kill_buffer(b));
    }

    /// Each Enter from the harness advances the PTY recording by one frame.
    #[test]
    #[ignore = "PTY child process for the detection replays"]
    fn replay_terminal_screens() {
        use std::io::Write;
        let Ok(recording) = std::fs::read("turn-screens.json") else {
            return;
        };
        let frames: Vec<String> = serde_json::from_slice(&recording).expect("screen recording");
        let mut out = std::io::stdout().lock();
        for screen in frames {
            out.write_all(screen.as_bytes()).expect("paint");
            out.flush().expect("flush the frame");
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).expect("next frame") == 0 {
                return;
            }
        }
        std::process::exit(0);
    }

    fn set_global(h: &mut Harness, name: &str, value: Value) {
        h.update(|cx| {
            let option = cx.editor().reg.options.id(name).expect("the option");
            let request = SetRequest {
                option,
                scope: OptScope::Global,
                value: Some(value),
                source: Source::Session,
            };
            store::set_now(cx, request).expect("a valid value");
        });
    }
}
