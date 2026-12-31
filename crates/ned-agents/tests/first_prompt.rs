// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Queued context must never submit a draft or answer a permission request between paste and Enter.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test waits for real programs, never on the core"
)]

mod first_prompt {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ned_agents::api::{self, AgentError};
    use ned_agents::first_prompt;
    use ned_agents::hub::{self, AgentSpec};
    use ned_agents::session::AgentState;
    use ned_app::headless::{ClockMode, Harness, HarnessOpts, ext};
    use ned_base::SessionId;
    use ned_core::{AsyncCx, Cx};
    use ned_term::manager::Placement;

    const LIMIT: Duration = Duration::from_secs(40);

    const PROMPT: &str = "explain \"the\" café bug\nthen fix it, s'il te plaît";

    const CONTEXT: &str = "From buffer notes:1-2:\n```\nfn café() {}\n```\n";

    type Slot<T> = Rc<RefCell<Option<(T, Duration)>>>;

    fn harness() -> Harness {
        Harness::new(HarnessOpts {
            clock: ClockMode::Real,
            services: ext::services("term"),
            ..HarnessOpts::default()
        })
        .expect("a harness")
    }

    fn manual() -> Harness {
        Harness::new(HarnessOpts {
            services: ext::services("term"),
            ..Default::default()
        })
        .expect("editor")
    }

    fn mock() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/scenarios/agents-list/mock-agent")
    }

    fn mock_spec(h: &Harness, cli: &str, log: &Path, options: &[&str]) -> AgentSpec {
        let mut argv = ned_platform::test_tools::stand_in(&mock());
        argv.extend([
            OsString::from(cli),
            OsString::from("--log"),
            log.as_os_str().to_owned(),
        ]);
        argv.extend(options.iter().map(OsString::from));
        AgentSpec {
            kind: Arc::from(cli),
            argv,
            cwd: h.fixture().dir().to_path_buf(),
            project: None,
            placement: Placement::Hidden,
        }
    }

    fn start(h: &mut Harness, cli: &str, log: &Path, options: &[&str]) -> SessionId {
        let spec = mock_spec(h, cli, log, options);
        let id = h.update(|cx| hub::start(cx, spec)).expect("started");
        assert!(
            state(h, id).is_some(),
            "{cli} did not start: {}",
            h.buffer("Messages")
        );
        id
    }

    /// The harness runs the core to quiet after each call. Waiting for `go` keeps the mock
    /// from finishing startup before the test has queued its input.
    fn start_loading(h: &mut Harness, cli: &str, log: &Path, options: &[&str]) -> SessionId {
        let mut args = vec!["--wait-for", "go"];
        args.extend_from_slice(options);
        start(h, cli, log, &args)
    }

    fn release_mocks(h: &Harness) {
        h.fixture().write("go", "").expect("release the loading mocks");
    }

    fn logged(log: &Path) -> Vec<(String, String)> {
        let Ok(text) = std::fs::read_to_string(log) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .map(|v| {
                (
                    v["via"].as_str().unwrap_or("").to_owned(),
                    v["text"].as_str().unwrap_or("").to_owned(),
                )
            })
            .collect()
    }

    fn count(log: &Path, via: &str) -> usize {
        logged(log).iter().filter(|(how, _)| how == via).count()
    }

    /// The mock logs `typed` only for submitted prompts.
    fn prompts(log: &Path) -> Vec<String> {
        logged(log)
            .into_iter()
            .filter_map(|(via, text)| (via == "typed").then_some(text))
            .collect()
    }

    fn wait_prompts(h: &mut Harness, logs: &[PathBuf]) -> Vec<Vec<String>> {
        let all = |_: &Harness| logs.iter().all(|log| !prompts(log).is_empty());
        if h.wait_for(all, LIMIT).is_err() {
            let seen: Vec<_> = logs.iter().map(|l| logged(l)).collect();
            panic!("the mocks took no prompt: {seen:?}\n{}", h.buffer("Messages"));
        }
        logs.iter().map(|l| prompts(l)).collect()
    }

    fn state(h: &Harness, id: SessionId) -> Option<AgentState> {
        h.core()
            .read(|r| hub::session(r.editor(), id).map(|s| s.state))
            .ok()
            .flatten()
    }

    fn wait_state(h: &mut Harness, id: SessionId, wanted: AgentState) {
        if h.wait_for(|h| state(h, id) == Some(wanted), LIMIT).is_err() {
            panic!("never {wanted:?}: {:?}\n{}", state(h, id), h.buffer("Messages"));
        }
    }

    fn spawn<T, F>(h: &mut Harness, f: impl FnOnce(AsyncCx) -> F + 'static) -> Slot<T>
    where
        T: 'static,
        F: Future<Output = T> + 'static,
    {
        let slot = Rc::new(RefCell::new(None));
        let out = Rc::clone(&slot);
        h.run("test", move |core| async move {
            let started = Instant::now();
            let value = f(core).await;
            *out.borrow_mut() = Some((value, started.elapsed()));
        });
        slot
    }

    /// Queues the prompt before yielding to the core. Between harness calls the mock can
    /// finish loading or exit, so the prompt would miss the startup gate.
    fn prompt_at_start(
        h: &mut Harness,
        start: impl FnOnce(&mut Cx<'_>) -> SessionId + 'static,
    ) -> Slot<Result<AgentState, AgentError>> {
        spawn(h, move |core| async move {
            let id = core.update(start).expect("start outside an update");
            api::prompt(&core, id, PROMPT, None).await
        })
    }

    fn answer<T>(h: &mut Harness, slot: &Slot<T>) -> (T, Duration) {
        if h.wait_for(|_| slot.borrow().is_some(), LIMIT).is_err() {
            panic!("never answered");
        }
        slot.borrow_mut().take().expect("an answer")
    }

    fn wait_echo(h: &mut Harness, text: &str) {
        let says = |h: &Harness| h.echo().is_some_and(|echo| echo.contains(text));
        if h.wait_for(says, LIMIT).is_err() {
            panic!("the echo area never said {text:?}: {:?}", h.echo());
        }
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn unbracketed_input_never_turns_context_lines_into_submissions() {
        let mut h = harness();
        let log = h.path("plain.log");
        let id = start_loading(&mut h, "claude", &log, &["--startup", "0.1", "--plain"]);
        h.update(|cx| api::paste(cx, id, CONTEXT)).expect("queued");
        let ready = spawn(
            &mut h,
            move |core| async move { first_prompt::ready(&core, id).await },
        );
        release_mocks(&h);
        let (result, _) = answer(&mut h, &ready);
        assert!(matches!(result, Err(AgentError::Cmd(_))), "{result:?}");
        wait_echo(&mut h, "has not enabled bracketed paste");
        assert!(logged(&log).is_empty());
        assert!(h.update(|cx| api::paste(cx, id, "one\rtwo")).is_err());
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn the_startup_deadline_is_not_evidence_that_the_agent_takes_context() {
        let mut h = manual();
        let log = h.path("loading.log");
        let id = start_loading(&mut h, "codex", &log, &["--still"]);
        let term = h
            .update(|cx| {
                let buffer = hub::session(cx.editor(), id)?.surface.buffer()?;
                ned_term::manager::terminal(cx.editor(), buffer)
            })
            .expect("the mock's terminal");
        h.wait_for(
            |_| ned_agents::detect::read_screen(&term).is_ok_and(|s| s.contains("Starting codex")),
            LIMIT,
        )
        .expect("the mock is waiting for startup");
        h.update(|cx| api::paste(cx, id, CONTEXT)).expect("queued");
        let ready = spawn(
            &mut h,
            move |core| async move { first_prompt::ready(&core, id).await },
        );
        h.advance(api::READY_TIMEOUT);
        assert!(matches!(
            ready.borrow().as_ref(),
            Some((Err(AgentError::Timeout), _))
        ));
        assert!(logged(&log).is_empty());
        assert!(h.echo().is_some_and(|s| s.contains("the context was not sent")));
        h.update(|cx| hub::kill(cx, id)).expect("stop");
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn an_edited_draft_and_the_old_transcript_never_authorize_another_enter() {
        let mut h = harness();
        let log = h.path("draft.log");
        let id = start_loading(
            &mut h,
            "claude",
            &log,
            &["--startup", "0.1", "--ignore-submit", "--replace-draft"],
        );
        let text = "check this particular draft";
        let sent = spawn(&mut h, move |core| async move {
            api::prompt(&core, id, text, None).await
        });
        release_mocks(&h);
        assert!(matches!(answer(&mut h, &sent).0, Err(AgentError::Stalled(_))));
        assert_eq!(logged(&log), [("ignored".to_owned(), text.to_owned())]);
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_dropped_paste_goes_once_more_and_a_lost_one_says_so() {
        let mut h = harness();
        let dir = h.fixture().dir().to_path_buf();
        let (once, twice) = (dir.join("once.log"), dir.join("twice.log"));
        let retried = mock_spec(&h, "opencode", &once, &["--startup", "0.5", "--drop", "1"]);
        let lost = mock_spec(&h, "opencode", &twice, &["--startup", "0.5", "--drop", "2"]);
        let prompted = prompt_at_start(&mut h, move |cx| {
            let retried = hub::start(cx, retried).expect("started");
            let lost = hub::start(cx, lost).expect("started");
            api::paste(cx, lost, CONTEXT).expect("held");
            retried
        });
        let logs = wait_prompts(&mut h, std::slice::from_ref(&once));
        assert_eq!(logs[0], [PROMPT]);
        assert_eq!(
            count(&once, "dropped"),
            1,
            "pasted once more: {:?}",
            logged(&once)
        );
        let (outcome, _) = answer(&mut h, &prompted);
        assert!(outcome.is_ok(), "{outcome:?}");
        wait_echo(&mut h, "/opencode<2>: the context was not sent: ");
        let echo = h.echo().unwrap_or_default();
        assert!(
            echo.contains("did not show what it was sent within 2 s"),
            "{echo}"
        );
        assert_eq!(count(&twice, "dropped"), 2, "{:?}", logged(&twice));
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn what_waits_for_an_agent_that_ends_while_it_starts_fails_and_says_so() {
        let mut h = harness();
        let log = h.path("opencode.log");
        let spec = mock_spec(&h, "opencode", &log, &["--startup", "1", "--die"]);
        let prompted = prompt_at_start(&mut h, move |cx| {
            let id = hub::start(cx, spec).expect("started");
            api::paste(cx, id, CONTEXT).expect("held");
            id
        });
        let (outcome, _) = answer(&mut h, &prompted);
        assert!(matches!(outcome, Err(AgentError::NotRunning)), "{outcome:?}");
        wait_echo(&mut h, ": the context was not sent: it ended");
        let messages = h.buffer("Messages");
        assert!(
            messages.lines().any(|line| line.ends_with("exited with code 1")),
            "{messages}"
        );
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_permission_request_between_paste_and_enter_is_left_for_the_user() {
        let mut h = harness();
        let log = h.path("blocked.log");
        let id = start(&mut h, "opencode", &log, &["--startup", "0"]);
        wait_state(&mut h, id, AgentState::Idle);
        let task = spawn(&mut h, move |core| async move {
            api::prompt(&core, id, PROMPT, None).await
        });
        h.update(|cx| {
            hub::report(
                cx,
                hub::StateReport {
                    session: id,
                    state: AgentState::Blocked,
                    source: ned_agents::session::StateSource::Hooks,
                    reason: Some("permission".into()),
                },
            )
        })
        .expect("blocked");
        let (result, _) = answer(&mut h, &task);
        assert!(matches!(result, Err(AgentError::Blocked(_))), "{result:?}");
        assert!(prompts(&log).is_empty());
    }
}
