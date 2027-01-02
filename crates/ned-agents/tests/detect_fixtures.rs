// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The Claude screens come from `tests/data/agents/claude`. Both `idle` and `done` show an idle prompt.
//! The reply fixtures in `tests/data/oracles/agents/replies/` show Codex and Gemini CLI against a mock API.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test reads its fixtures and waits for a real program, never on the core"
)]

mod detect {
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ned_agents::detect::manifest::bundled;
    use ned_agents::detect::read_screen;
    use ned_agents::detect::regions::Input;
    use ned_agents::detect::reply::{LastReply, ReplyCut};
    use ned_agents::hub::{self, AgentSpec};
    use ned_agents::session::{AgentState, Surface};
    use ned_agents::{api, list_buffer};
    use ned_app::headless::{Harness, HarnessOpts, ext};
    use ned_base::SessionId;
    use ned_core::list::Visit;
    use ned_term::manager::{self, Placement};
    use ned_vt::TerminalBackend;

    /// Keep herdr's rule IDs here so a rename changes only this table.
    const FIXTURES: [(&str, &str, AgentState, &str); 4] = [
        ("idle", "✳ Claude Code", AgentState::Idle, "live_prompt_box"),
        (
            "working",
            "⠋ Claude Code",
            AgentState::Working,
            "osc_title_working",
        ),
        (
            "blocked",
            "✳ Claude Code",
            AgentState::Blocked,
            "bash_permission_prompt",
        ),
        ("done", "✳ Claude Code", AgentState::Idle, "live_prompt_box"),
    ];

    fn repo() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn fixture(name: &str) -> PathBuf {
        repo().join(format!("tests/data/oracles/agents/screens/{name}.txt"))
    }

    #[test]
    fn the_claude_manifest_says_each_fixtures_state() {
        let manifest = bundled("claude").expect("the bundled Claude manifest");
        for (name, title, state, rule) in FIXTURES {
            let screen = fs::read_to_string(fixture(name)).expect("the fixture");
            let detection = manifest.evaluate(Input {
                screen: &screen,
                title,
                progress: "",
            });
            assert_eq!(detection.state, state, "{name}: {detection:?}");
            assert_eq!(detection.reason.as_deref(), Some(rule), "{name}");
            assert_eq!(
                detection.visible_blocker,
                state == AgentState::Blocked,
                "{name}: the dialog is a visible blocker"
            );
            assert_eq!(
                (detection.visible_idle, detection.visible_working),
                (state == AgentState::Idle, state == AgentState::Working),
                "{name}: the evidence in sight"
            );
        }
    }

    #[test]
    fn permission_evidence_distinguishes_an_approval_from_an_input_menu() {
        use ned_agents::session::WaitFor::{Input as NeedsInput, Permission};
        for (kind, title, screen, expected) in [
            ("amp", "Plugin confirmation needed", "", Permission),
            (
                "copilot",
                "",
                "❯ Yes, allow\nEnter sel\nect · Esc cancel",
                Permission,
            ),
            (
                "copilot",
                "",
                "│ Esc cancel │\n│ Enter sel\nect │\n╰────╯",
                NeedsInput,
            ),
            ("copilot", "", "E\nnter sele\nct · Es\nc cancel", NeedsInput),
            (
                "droid",
                "",
                "> Yes, allow\n↑↓ to navigate · Enter to select · Esc to cancel",
                Permission,
            ),
            ("kilo", "", "△ Permission required", Permission),
            ("kilo", "", "↑↓ select · enter submit · esc dismiss", NeedsInput),
            ("opencode", "", "△ Permission required", Permission),
            ("opencode", "", "⇆ tab · enter toggle · esc dismiss", NeedsInput),
            ("qodercli", "", "Permission required", Permission),
            ("qodercli", "", "Enter your response", NeedsInput),
            (
                "grok",
                "Action Required",
                "┃ 2 (○) Yes, proceed\n1/3:select │ ctrl+o:yolo │ ctrl+c:cancel",
                Permission,
            ),
        ] {
            let result = bundled(kind).expect(kind).evaluate(Input {
                screen,
                title,
                progress: "",
            });
            assert_eq!(
                (result.state, result.wait_for),
                (AgentState::Blocked, Some(expected)),
                "{kind}: {screen}"
            );
        }
    }

    #[test]
    fn copilot_recognizes_activity_above_the_composer_and_wrapped_interrupt_hints() {
        let manifest = bundled("copilot").expect("Copilot manifest");
        for screen in [
            "run · ● Waiting for background agents\n1\n2\n3\n4\n5\n6\n7",
            "⠼ Waiting for background agents · 1 running",
            "◉ Searching (Ctrl+C interrupt)",
            "plan · ○ Reading files\n · 2.1 KiB (Esc Esc interrupt)",
        ] {
            let result = manifest.evaluate(Input {
                screen,
                ..Input::default()
            });
            assert_eq!(result.state, AgentState::Working, "{screen}");
            assert!(result.visible_working, "{screen}");
        }
        let unrelated = manifest.evaluate(Input {
            screen: "Enter select\nThe previous message mentioned Esc cancel",
            ..Input::default()
        });
        assert_ne!(unrelated.state, AgentState::Blocked);
    }

    #[test]
    fn static_titles_and_old_dialogs_do_not_decide_the_current_turn() {
        use ned_agents::session::WaitFor;
        for (kind, screen, state, wait) in [
            (
                "copilot",
                "Enter to select · Esc to cancel\n──────────\n❯ Type @ to\nmention files\n──────────\nshift+tab switch mode",
                AgentState::Idle,
                None,
            ),
            (
                "copilot",
                "Which file?\nEnter to submit · Esc to cancel",
                AgentState::Blocked,
                Some(WaitFor::Input),
            ),
            ("copilot", "Ctrl+Q to queue", AgentState::Working, None),
            (
                "codex",
                "Allow command?\n›\n  ? for shortcuts",
                AgentState::Idle,
                None,
            ),
            (
                "codex",
                "› transcript\n↑/↓ to scroll · pgup/pgdn to scroll · home/end to jump · q to quit\nesc to edit prev",
                AgentState::Unknown,
                None,
            ),
            (
                "codex",
                "• Reconnect failed — check the endpoint, then relaunch (2s)",
                AgentState::Error,
                None,
            ),
            ("codex", "launching…", AgentState::Unknown, None),
            // codex-cli 0.180.0.
            (
                "codex",
                "▸ Worked for 14s • 11:11 AM\n\n• Hello! 👋\n\n› Ask Codex to do anything\n\n  GPT-6.3 Astra persistent · /srv/demo · Say hello\n  ← for agents · ? for shortcuts          ∞ Persistent",
                AgentState::Idle,
                None,
            ),
            (
                "copilot",
                "✗ Execution failed: Error: Network unavailable\n──────────\n❯ Type @ to mention files\n──────────",
                AgentState::Error,
                None,
            ),
            (
                "copilot",
                "✗ Execution failed: Error: Network unavailable\n● Reply from the next turn\n──────────\n❯ Type @ to mention files\n──────────",
                AgentState::Idle,
                None,
            ),
        ] {
            let detection = bundled(kind).expect(kind).evaluate(Input {
                screen,
                title: "Project",
                progress: "",
            });
            assert_eq!(
                (detection.state, detection.wait_for),
                (state, wait),
                "{kind} {screen}"
            );
        }
    }

    const CODEX_REPLY: &str = "\
The greeting works. This paragraph is deliberately longer than one hundred columns so that the
terminal has to wrap it onto a second row.

• first point
• second point

if true; then
    echo hello
fi

Next step: run the tests.";

    /// Gemini CLI adds line numbers to the same code block that Codex shows unnumbered.
    const GEMINI_REPLY: &str = "\
The greeting works. This paragraph is deliberately longer than one hundred columns so that the
terminal has to wrap it onto a second row.

 - first point
 - second point

 1 if true; then
 2     echo hello
 3 fi

Next step: run the tests.";

    fn recorded(name: &str) -> String {
        fs::read_to_string(repo().join(format!("tests/data/oracles/agents/replies/{name}.txt")))
            .expect("a recording")
    }

    fn whole(cut: &ReplyCut, screen: &str) -> Option<String> {
        match cut.last(screen) {
            LastReply::Whole { reply, .. } => Some(reply),
            _ => None,
        }
    }

    #[test]
    fn the_last_reply_is_cut_out_of_recorded_terminals() {
        let short = "Use ls to list files.\n\nThat is the older reply.";
        for (name, reply) in [
            ("codex-turn", CODEX_REPLY),
            // Outside the alternate screen, earlier turns and a tool call precede the reply.
            ("codex-inline", CODEX_REPLY),
            ("codex-tip", short),
            // The newer prompt has no reply yet.
            ("codex-interrupted", CODEX_REPLY),
            // Ignore command notices and tool calls when looking for the last reply.
            ("codex-notice", short),
            ("codex-refused", "I'll look at the greeting first."),
            ("codex-notices", short),
            ("codex-notice-folded", CODEX_REPLY),
            ("gemini-turn", GEMINI_REPLY),
            ("gemini-refused", "I'll look at the greeting first."),
        ] {
            let kind = name.split('-').next().expect("a kind");
            let cut = bundled(kind).expect(kind).reply.clone().expect("a reply table");
            let screen = recorded(name);
            assert!(cut.shows_all(&screen, false), "{name}");
            assert_eq!(whole(&cut, &screen).as_deref(), Some(reply), "{name}");
        }
        for (name, first, last) in [
            (
                "codex-markdown",
                "# Heading one\n\nSome",
                "└── lib.rs\n\nWorked for me.",
            ),
            (
                "gemini-markdown",
                "Heading one\n\nSome",
                "└── lib.rs\n\nWorked for me.",
            ),
        ] {
            let kind = name.split('-').next().expect("a kind");
            let cut = bundled(kind).expect(kind).reply.clone().expect("a reply table");
            let reply = whole(&cut, &recorded(name)).expect(name);
            assert!(
                reply.starts_with(first) && reply.ends_with(last),
                "{name}:\n{reply}"
            );
        }
    }

    #[test]
    fn a_reply_that_is_not_all_in_sight_is_not_cut() {
        let codex = bundled("codex")
            .expect("codex")
            .reply
            .clone()
            .expect("a reply table");
        // Taller than the window: its first line is out of the full-screen view.
        assert_eq!(codex.last(&recorded("codex-long")), LastReply::Missing);
        // Scrolling back or opening the `/diff` panel can hide part of the reply.
        for name in ["codex-scrolled", "codex-panel"] {
            assert!(!codex.shows_all(&recorded(name), true), "{name}");
        }
        assert!(codex.shows_all(&recorded("codex-turn"), true));
        let gemini = bundled("gemini")
            .expect("gemini")
            .reply
            .clone()
            .expect("a reply table");
        assert!(
            !gemini.shows_all(&recorded("gemini-turn"), true),
            "its full-screen view does not say when it is scrolled back"
        );
        assert!(
            bundled("opencode").expect("opencode").reply.is_none(),
            "nothing on its screen tells a reply from a tool's output"
        );
    }

    #[test]
    fn what_stands_below_the_last_reply_says_whether_the_agent_works() {
        for (name, busy) in [
            // Its status line starts like a reply.
            ("codex-working", true),
            ("codex-still-working", true),
            ("codex-still-unbound", true),
            ("codex-permission", true),
            ("gemini-working", true),
            ("gemini-permission", true),
            ("codex-turn", false),
            ("codex-inline", false),
            ("codex-tip", false),
            ("codex-interrupted", false),
            ("codex-notices", false),
            ("codex-refused", false),
            ("gemini-turn", false),
            ("gemini-markdown", false),
            ("gemini-refused", false),
        ] {
            let manifest = bundled(name.split('-').next().expect("a kind")).expect("a manifest");
            let cut = manifest.reply.as_ref().expect("a reply table");
            let text = recorded(name);
            let LastReply::Whole { rest, .. } = cut.last(&text) else {
                panic!("{name}: no reply");
            };
            let detection = manifest.evaluate(Input {
                screen: &rest,
                title: "",
                progress: "",
            });
            let state = matches!(detection.state, AgentState::Working | AgentState::Blocked);
            assert_eq!(
                state || cut.is_working(&rest),
                busy,
                "{name}: {detection:?}\n{rest}"
            );
        }
    }

    /// Codex wraps headings at spaces and hyphens and indents continuation lines.
    fn wrapped(line: &str, width: usize) -> String {
        let mut rows = vec![String::new()];
        for word in line.split_inclusive([' ', '-']) {
            let row = rows.last().expect("a row");
            if row.chars().count() + word.trim_end().chars().count() > width {
                rows.push("  ".to_owned());
            }
            rows.last_mut().expect("a row").push_str(word);
        }
        let rows: Vec<&str> = rows.iter().map(|row| row.trim_end()).collect();
        rows.join("\n")
    }

    #[test]
    fn the_queue_of_codex_is_not_the_reply_in_a_window_of_any_width() {
        let cut = bundled("codex")
            .expect("codex")
            .reply
            .clone()
            .expect("a reply table");
        let screen = recorded("codex-working");
        let status = "• Working (3s • esc to interrupt)";
        assert!(screen.contains(status), "the recording");
        for heading in [
            "• Messages to be submitted after next tool call (press esc to interrupt and send immediately)",
            "• Messages to be submitted after next tool call",
            "• Messages to be submitted at end of turn",
            "• Queued follow-up inputs",
        ] {
            assert!(cut.is_working(heading), "only the heading is visible: {heading}");
            for width in 14..=100 {
                let mut shown = status.to_owned();
                if status.chars().count() > width {
                    shown = status.chars().take(width - 1).chain(['…']).collect();
                }
                let queue = format!("{shown}\n\n{}\n  ↳ and then this", wrapped(heading, width));
                let screen = screen.replace(status, &queue);
                let LastReply::Whole { reply, rest } = cut.last(&screen) else {
                    panic!("{width}: no reply\n{screen}");
                };
                assert!(!reply.contains("and then this"), "{width}: {reply}");
                assert!(cut.is_working(&rest), "{width}: {rest}");
            }
        }
    }

    fn state(h: &mut Harness, id: SessionId) -> Option<AgentState> {
        h.update(|cx| hub::session(cx.editor(), id).map(|s| s.state))
    }

    fn reach(h: &mut Harness, id: SessionId, want: AgentState) {
        let started = Instant::now();
        while state(h, id) != Some(want) {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "never {want:?}:\n{}",
                h.screen()
            );
            h.advance(Duration::from_millis(250));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn capture(h: &mut Harness, id: SessionId) -> (String, String) {
        let b = match h
            .update(|cx| hub::session(cx.editor(), id))
            .expect("a session")
            .surface
        {
            Surface::Terminal(b) => b,
            other => panic!("a terminal, not {other:?}"),
        };
        let shared = h
            .update(|cx| manager::terminal(cx.editor(), b))
            .expect("a terminal");
        (
            read_screen(&shared).expect("complete screen"),
            shared.with_backend(|vt| vt.title()),
        )
    }

    fn check(name: &str, (screen, title): (String, String)) {
        let expected = FIXTURES.iter().find(|f| f.0 == name).expect("a fixture").1;
        assert_eq!(title, expected, "{name}'s title");
        let path = fixture(name);
        if std::env::var_os("NED_BLESS").is_some_and(|v| v == "1") {
            fs::create_dir_all(path.parent().expect("a directory")).expect("the directory");
            fs::write(&path, &screen).expect("the fixture is written");
            return;
        }
        let stored = fs::read_to_string(&path).expect("the fixture (bless with NED_BLESS=1)");
        // The grid's blank rows at the bottom follow the window's height, which the frame's mode line sets.
        assert_eq!(
            screen.trim_end_matches('\n'),
            stored.trim_end_matches('\n'),
            "{name}: the scripted agent draws another screen"
        );
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn the_scripted_agent_draws_the_fixtures() {
        let mut h = Harness::new(HarnessOpts {
            services: ext::services("term"),
            ..HarnessOpts::default()
        })
        .expect("a harness");
        let fake = repo().join("tests/data/agents/claude");
        let spec = AgentSpec {
            kind: Arc::from("claude"),
            argv: vec![
                OsString::from("python3"),
                OsString::from("-I"),
                fake.into_os_string(),
            ],
            cwd: h.fixture().dir().to_path_buf(),
            project: None,
            placement: Placement::Hidden,
        };
        let id = h.update(|cx| hub::start(cx, spec)).expect("started");
        let started = Instant::now();
        while !capture(&mut h, id).0.contains("? for shortcuts") {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the agent never drew its prompt box"
            );
            h.settle();
            std::thread::sleep(Duration::from_millis(20));
        }
        reach(&mut h, id, AgentState::Idle);
        check("idle", capture(&mut h, id));
        h.run("prompt", move |core| async move {
            api::prompt(&core, id, "write the tests 4s", None).await
        });
        h.advance(api::SUBMIT_DELAY);
        reach(&mut h, id, AgentState::Working);
        check("working", capture(&mut h, id));
        reach(&mut h, id, AgentState::Done);
        check("done", capture(&mut h, id));
        h.update(|cx| list_buffer::show(cx, id, Visit::Here))
            .expect("seen");
        h.run("ask", move |core| async move {
            api::prompt(&core, id, "ask to clean", None).await
        });
        h.advance(api::SUBMIT_DELAY);
        reach(&mut h, id, AgentState::Blocked);
        check("blocked", capture(&mut h, id));
        h.update(|cx| hub::kill(cx, id)).expect("killed");
    }
}
