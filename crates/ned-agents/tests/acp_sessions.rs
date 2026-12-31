// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The fake adapter runs as a real job so login, retry and shutdown exercise process ownership.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs, never on the core"
)]

mod acp;

use std::path::Path;
use std::time::Duration;

use acp::*;
use ned_agents::hub;
use ned_agents::session::{AgentState, Surface};
use ned_api::server::identity;
use ned_app::assemble::ServiceOverrides;
use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_core::prompt::choice::REST;
use ned_core::value::Value;
use ned_proc::Reach;
use ned_store::{StoreConfig, StoreService};
use ned_term::manager;

#[test]
fn a_new_agent_asks_for_its_folder_then_runs_its_adapter_outside_the_terminals_context() {
    let Some(mut h) = harness(&[]) else { return };
    let record = h.fixture().dir().join("record.jsonl");
    let fake = fake().expect("the fake");
    set_adapter(&mut h, &fake, &["--record", &record.to_string_lossy()]);
    h.core()
        .services()
        .env
        .export("CLAUDE_CODE_SSE_PORT", Some("4242".into()), Reach::TERMINALS);
    let origin = lua(&mut h, "return ned.buffer.current().name");
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    wait(&mut h, "announced", |h| said(h, "Codex: starting"));
    assert!(
        said(&h, "to stop)"),
        "the echo names the stop key: {}",
        h.buffer("Messages")
    );
    let session = wait_state(&mut h, AgentState::Idle);
    assert_eq!(&*session.kind, "codex");
    assert_eq!(session.native_id.as_deref(), Some("fake-session-1"));
    assert!(session.resume.is_none());
    let text = thread_text(&mut h, thread_of(&session));
    assert!(said(&h, "Codex: ready"));
    assert_eq!(text, "\n");
    let start = recorded(&record)
        .into_iter()
        .next()
        .expect("the fake recorded its start");
    let env = &start["env"];
    assert!(
        env.get("CLAUDE_CODE_SSE_PORT").is_none(),
        "no terminal exports: {env}"
    );
    assert!(
        env["INSIDE_NED"].as_str().is_some_and(|v| v.ends_with(",job")),
        "{env}"
    );
    assert_eq!(env["TERM"], "dumb");
    // ned-api must associate `ned mcp` under the adapter with the same session.
    let (_, pid) = jobs_of(&h, &session)
        .into_iter()
        .next()
        .expect("the adapter's job");
    let pid = pid.expect("it runs");
    wait(&mut h, "registered", |h| {
        h.core()
            .read(|r| identity::roles(r.editor()))
            .ok()
            .flatten()
            .is_some_and(|roles| {
                let child = u32::MAX - 1;
                let parent = |p: u32| (p == child).then_some(pid);
                roles.identify(Some(child), std::process::id(), parent).session == Some(session.id)
            })
    });
    run(&mut h, "live.back");
    assert_eq!(lua(&mut h, "return ned.buffer.current().name"), origin);
}

#[test]
fn an_agent_without_an_access_token_does_not_start() {
    let Some(mut h) = harness(&[]) else { return };
    let roles = h
        .update(|cx| identity::roles(cx.editor()))
        .expect("the API's roles");
    roles.take_randomness_from(|_| Err(getrandom::Error::UNSUPPORTED));
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    wait(&mut h, "refused", |h| said(h, "cannot issue an access token"));
    assert!(acp(&h).is_none());
    assert!(!said(&h, "Codex: starting"));
}

#[test]
fn the_agent_picker_offers_an_agent_whose_adapter_is_installed() {
    let Some(mut h) = harness(&[]) else { return };
    let fake = fake().expect("the fake");
    lua(
        &mut h,
        &format!(
            "ned.opt.prompt.layout = 'list'
             ned.opt.agents.choose = true
             ned.opt.agents.default = 'claude'
             ned.opt.agents.use_acp = {{ 'opencode' }}
             ned.opt.agents.executables = {{ opencode = '/no/such/opencode', kilo = '/no/such/kilo' }}
             ned.opt.agents.acp_adapters = {{ opencode = {{ command = {} }} }}",
            quoted(&fake.to_string_lossy())
        ),
    );
    run(&mut h, "agents.new_here");
    wait(&mut h, "offered", |h| h.screen().contains("opencode"));
    assert!(!h.screen().contains("opencode in a terminal"));
    assert!(
        !h.screen().contains("kilo"),
        "not installed at all: {}",
        h.screen()
    );
}

#[test]
fn refreshing_an_agents_age_during_the_picker_keeps_the_first_prompt_with_the_new_agent() {
    for selection in [None, Some("codex"), Some("0s")] {
        let Some(mut h) = harness(&[]) else { return };
        let old = start(&mut h);
        run(&mut h, "live.back");
        let log = h.fixture().dir().join("gemini.jsonl");
        lua(
            &mut h,
            &format!(
                "ned.opt.agents.choose = true
                 ned.opt.agents.use_acp = {{ 'gemini' }}
                 ned.opt.agents.acp_adapters = {{ gemini = {{ command = {}, label = 'Gemini',
                   args = {{ '--record', {} }} }} }}",
                quoted(&fake().expect("adapter").to_string_lossy()),
                quoted(&log.to_string_lossy()),
            ),
        );
        run(&mut h, "agents.list");
        let before = h.buffer("agents");
        if let Some(text) = selection {
            let at = before.find(text).expect("text in the original row");
            select_region(&mut h, at, at + text.len());
        }
        run(&mut h, "agents.new_here");
        wait(&mut h, "agent picker", |h| h.screen().contains("Agent ("));
        h.advance(Duration::from_secs(2));
        wait(&mut h, "age updated", |h| h.buffer("agents") != before);
        h.type_text("gemini").keys("RET");
        wait(&mut h, "new agent", |h| said(h, "Gemini: ready"));
        h.type_text("please compare these").keys("RET");
        wait(&mut h, "reply", |h| h.screen().contains("You said:"));
        let sent = recorded(&log)
            .into_iter()
            .find(|msg| msg["method"] == "session/prompt")
            .expect("Gemini's prompt");
        let blocks = sent["params"]["prompt"].as_array().expect("prompt blocks");
        assert_eq!(blocks.last().expect("message")["text"], "please compare these");
        if selection == Some("codex") {
            assert_eq!(blocks.len(), 2);
            assert!(blocks[0]["text"].as_str().expect("region").contains("\ncodex\n"));
        } else {
            assert_eq!(blocks.len(), 1, "a changed age must not be attached");
        }
        assert!(!thread_text(&mut h, thread_of(&old)).contains("compare these"));
    }
}

#[test]
#[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
fn the_terminal_row_runs_the_agents_own_program() {
    let Some(mut h) = harness(&[]) else { return };
    let program = fake().expect("the fake");
    lua(
        &mut h,
        &format!(
            "ned.opt.prompt.layout = 'list'
             ned.opt.agents.choose = true
             ned.opt.agents.executables = {{ codex = {} }}",
            quoted(&program.to_string_lossy())
        ),
    );
    run(&mut h, "agents.new_here");
    wait(&mut h, "both choices", |h| {
        h.screen().contains("codex in a terminal")
    });
    assert_eq!(
        lua(&mut h, "return ned.picker.session().current").as_str(),
        Some("codex")
    );
    h.type_text("codex in a terminal").keys("RET");
    wait(&mut h, "the terminal", |h| {
        h.core()
            .read(|r| {
                let ed = r.editor();
                hub::sessions(ed).iter().any(|s| {
                    let Surface::Terminal(b) = s.surface else {
                        return false;
                    };
                    manager::launch_spec(ed, b)
                        .is_some_and(|spec| spec.argv.len() == 1 && spec.argv[0] == program.as_os_str())
                })
            })
            .expect("a read")
    });
    assert!(acp(&h).is_none());
}

fn claude() -> Option<Harness> {
    let mut h = harness(&[])?;
    let program = quoted(&fake()?.to_string_lossy());
    lua(
        &mut h,
        &format!(
            "ned.opt.prompt.layout = 'list'
             ned.opt.agents.default = 'claude'
             ned.option.reset('agents.use_acp')
             ned.opt.agents.executables = {{ claude = {program} }}
             ned.opt.agents.acp_adapters = {{ claude = {{
               command = {program}, label = 'My Claude',
               args = {{ '--handshake', 'claude', '--marker', 'logged-in', '--record', 'record.jsonl' }}
             }} }}"
        ),
    );
    Some(h)
}

#[test]
fn claude_has_one_row_until_opt_in_then_the_conversation_comes_first() {
    let Some(mut h) = claude() else { return };
    lua(&mut h, "ned.opt.agents.choose = true");
    let rows = |h: &Harness| {
        h.screen()
            .lines()
            .map(str::trim)
            .filter(|row| row.starts_with("claude"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    run(&mut h, "agents.new_here");
    wait(&mut h, "Claude", |h| !rows(h).is_empty());
    assert_eq!(rows(&h), ["claude"]);
    h.keys("C-g");
    lua(&mut h, "ned.opt.append('agents.use_acp', 'claude')");
    run(&mut h, "agents.new_here");
    wait(&mut h, "both choices", |h| rows(h).len() == 2);
    assert_eq!(rows(&h), ["claude", "claude in a terminal"]);
    h.keys("RET");
    wait(&mut h, "trust", |h| h.screen().contains("Let My Claude"));
    h.keys("n");
}

fn terminal_login_question(h: &mut Harness) -> String {
    let unwrapped = |h: &Harness| h.screen().replace('\n', "");
    h.advance(REST);
    wait(h, "terminal login", |h| unwrapped(h).contains("in a terminal:"));
    unwrapped(h)
}

#[test]
fn claude_without_a_picker_uses_the_adapter_and_its_terminal_login_after_opt_in() {
    let Some(mut h) = claude() else { return };
    lua(&mut h, "ned.opt.append('agents.use_acp', 'claude')");
    run(&mut h, "agents.new_here");
    wait(&mut h, "trust", |h| h.screen().contains("Let My Claude"));
    h.advance(Duration::from_millis(500)).keys("M-y");
    h.advance(REST);
    wait(&mut h, "login methods", |h| {
        h.screen().contains("Anthropic Console")
    });
    assert!(h.screen().contains("Claude Subscription"));
    let start = &recorded(&h.fixture().dir().join("record.jsonl"))[0];
    let argv = start["argv"].as_array().expect("arguments");
    assert!(!argv.iter().any(|arg| arg == "--hide-claude-auth"), "{argv:?}");
    h.keys("<down>").type_text("Console").keys("RET");
    let question = terminal_login_question(&mut h);
    assert!(question.contains("--console?"), "{question}");
    h.advance(Duration::from_millis(500)).keys("M-y");
    let session = wait_state(&mut h, AgentState::Idle);
    assert!(h.fixture().dir().join("logged-in").exists());
    assert!(thread_text(&mut h, thread_of(&session)).contains("Logged in."));
}

#[test]
fn claude_with_subscription_login_hidden_points_to_the_terminal() {
    let Some(mut h) = claude() else { return };
    lua(
        &mut h,
        "ned.opt.append('agents.use_acp', 'claude')
         local adapters = ned.opt.agents.acp_adapters
         table.insert(adapters.claude.args, '--hide-claude-auth')
         ned.opt.agents.acp_adapters = adapters",
    );
    run(&mut h, "agents.new_here");
    wait(&mut h, "trust", |h| h.screen().contains("Let My Claude"));
    h.advance(Duration::from_millis(500)).keys("M-y");
    let failed = wait_state(&mut h, AgentState::Error);
    let text = thread_text(&mut h, thread_of(&failed));
    assert!(
        text.contains("Claude Agent needs an Anthropic API key or a Console account"),
        "{text}"
    );
    assert!(
        text.contains("claude.ai subscription") && text.contains("claude in a terminal"),
        "{text}"
    );
    assert!(!text.contains("Log in once in a terminal"), "{text}");
}

#[test]
fn an_adapter_only_on_its_own_path_needs_no_detection_manifest() {
    let Some(mut h) = harness(&[]) else { return };
    let fake = fake().expect("the fake");
    lua(
        &mut h,
        &format!(
            "ned.opt.prompt.layout = 'list'
             ned.opt.agents.choose = true
             ned.opt.agents.executables = {{ codex = {} }}
             ned.opt.agents.use_acp = {{ 'localbot' }}
             ned.opt.agents.acp_adapters = {{ localbot = {{
               command = {}, env = {{ PATH = {} }}, label = 'Codex' }} }}",
            quoted(&fake.to_string_lossy()),
            quoted(&fake.file_name().expect("program").to_string_lossy()),
            quoted(&fake.parent().expect("directory").to_string_lossy()),
        ),
    );
    run(&mut h, "agents.new_here");
    wait(&mut h, "custom adapter offered", |h| {
        h.screen().contains("localbot")
    });
    h.type_text("localbot").keys("RET");
    answer_trust(&mut h, "y");
    let session = wait_state(&mut h, AgentState::Idle);
    assert_eq!(&*session.kind, "localbot");
}

#[test]
fn the_codex_defaults_in_the_agents_guide_include_a_command() {
    let mut h = Harness::new(HarnessOpts::default()).expect("editor");
    let settings = lua(
        &mut h,
        r#"
        ned.opt.agents.acp_adapters = {
          codex = {
            command = "codex-acp", label = "Codex",
            settings = { mode = "read-only", ["fast-mode"] = "on" },
          },
        }
        local a = ned.opt.agents.acp_adapters.codex
        return table.concat({a.command, a.settings.mode, a.settings["fast-mode"]}, " ")
    "#,
    );
    assert_eq!(settings.as_str(), Some("codex-acp read-only on"));
}

#[test]
fn a_buffer_without_a_folder_starts_no_agent() {
    let Some(mut h) = harness(&[]) else { return };
    h.update(|cx| {
        let ed = cx.editor();
        let scratch = ed.buffers.by_name("scratch").expect("scratch");
        ed.buffers.get_mut(scratch).expect("scratch").dir.clear();
    });
    run(&mut h, "agents.new_here");
    wait(&mut h, "refused", |h| {
        said(h, "This buffer has no folder to start an agent in")
    });
    assert!(acp(&h).is_none());
}

#[test]
fn the_folder_is_asked_about_once_and_a_no_starts_nothing() {
    let Some(mut h) = harness(&[]) else { return };
    let record = h.fixture().dir().join("refused.jsonl");
    let fake = fake().expect("the fake");
    set_adapter(&mut h, &fake, &["--record", &record.to_string_lossy()]);
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "n");
    wait(&mut h, "refused", |h| {
        h.buffer("Messages").contains("Codex was not started")
    });
    assert!(acp(&h).is_none(), "no session");
    assert!(!record.exists(), "no adapter ran, so no session request went out");
    let first = start(&mut h);
    let b = thread_of(&first);
    h.update(|cx| cx.editor().kill_buffer(b));
    wait(&mut h, "gone", |h| acp(h).is_none());
    let asked = h
        .buffer("Messages")
        .matches("Let Codex and other ACP agents work in")
        .count();
    run(&mut h, "agents.new_here");
    wait_state(&mut h, AgentState::Idle);
    assert_eq!(
        h.buffer("Messages")
            .matches("Let Codex and other ACP agents work in")
            .count(),
        asked,
        "a trusted folder is not asked about again"
    );
}

#[test]
fn a_trusted_folder_is_not_asked_about_after_a_restart() {
    let state = ned_platform::test_tools::Scratch::new("acp-trust").expect("a scratch folder");
    let work = state.join("work");
    std::fs::create_dir_all(&work).expect("the folder");
    let opened = || {
        let dir = state.join("state");
        HarnessOpts {
            services: ServiceOverrides {
                store: Some(std::sync::Arc::new(move |ctx| {
                    StoreService::open(StoreConfig {
                        dir: dir.clone(),
                        cpu: ctx.cpu.clone(),
                        clock: std::sync::Arc::clone(ctx.clock),
                        rt: ctx.rt.clone(),
                    })
                })),
                ..ServiceOverrides::default()
            },
            ..HarnessOpts::default()
        }
    };
    let in_work = |h: &mut Harness| {
        let scratch = state.to_path_buf();
        let work = work.clone();
        h.update(move |cx| {
            let ed = cx.editor();
            // This folder outlives both harnesses. Keep it outside any enclosing project.
            ed.projects.insert(scratch, None);
            let b = ed.buffers.by_name("scratch").expect("scratch");
            ed.buffers.get_mut(b).expect("scratch").dir = work;
        });
    };
    {
        let Some(mut h) = harness_with(&[], opened()) else {
            return;
        };
        in_work(&mut h);
        start(&mut h);
        let saved = state.join("state").join("acp-trust.json");
        wait(&mut h, "saved", |_| saved.exists());
    }
    let Some(mut h) = harness_with(&[], opened()) else {
        return;
    };
    in_work(&mut h);
    run(&mut h, "agents.new_here");
    wait_state(&mut h, AgentState::Idle);
    assert!(
        !said(&h, "Let Codex and other ACP agents work in"),
        "{}",
        h.buffer("Messages")
    );
    // A second instance forgets the folder after this one has cached the grant.
    let mut other = ned_store::Document::<ned_store::schema::acp_trust::AcpTrust>::open(
        state.join("state").join("acp-trust.json"),
    )
    .expect("the saved trust");
    let mut trust = other.get().clone();
    let folder = ned_platform::path::canonical(&work).expect("the folder");
    assert!(trust.forget(
        folder.to_str().expect("text"),
        ned_store::unix_seconds(std::time::SystemTime::now())
    ));
    other.set(trust);
    other.save().expect("forgotten on disk");
    let thread = thread_of(&acp(&h).expect("the session"));
    h.update(|cx| cx.editor().kill_buffer(thread));
    wait(&mut h, "gone", |h| acp(h).is_none());
    start(&mut h);

    run(&mut h, "agents.acp_forget_trust");
    wait(&mut h, "forgotten", |h| said(h, "ACP agents will ask again"));
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "n");
    wait(&mut h, "refused", |h| said(h, "Codex was not started"));
}

#[test]
fn trusted_project_files_reach_the_adapter_but_do_not_let_the_agent_in() {
    let files = vec![(
        ".ned/project.toml".to_owned(),
        "[env]\nACP_LEVEL = \"project\"\nACP_OWN = \"project\"\n".to_owned(),
    )];
    let opts = HarnessOpts {
        files,
        ..HarnessOpts::default()
    };
    let Some(mut h) = harness_with(&[], opts) else {
        return;
    };
    let dir = h.fixture().dir().to_path_buf();
    let record = dir.join("record.jsonl");
    let fake = fake().expect("the fake");
    lua(
        &mut h,
        &format!(
            "ned.opt.project.trusted_dirs = {{ {} }}
             ned.opt.agents.acp_adapters = {{ codex = {{
               command = {}, args = {{ '--record', {} }}, env = {{ ACP_OWN = 'adapter' }}, label = 'Codex' }} }}",
            quoted(&dir.to_string_lossy()),
            quoted(&fake.to_string_lossy()),
            quoted(&record.to_string_lossy()),
        ),
    );
    start(&mut h);
    let env = &recorded(&record)[0]["env"];
    assert_eq!(env["ACP_LEVEL"], "project");
    assert_eq!(env["ACP_OWN"], "adapter", "the adapter's own variables win");
}

#[test]
fn the_cancel_command_stops_a_slow_start() {
    let Some(mut h) = harness(&["--scenario", "slow-init", "--delay-ms", "5000"]) else {
        return;
    };
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    wait(&mut h, "announced", |h| said(h, "Codex: starting"));
    let session = acp(&h).expect("a starting session");
    assert_eq!(session.state, AgentState::Working);
    assert_eq!(session.turn, 0);
    h.type_text("for later").keys("C-c C-c");
    run(&mut h, "agents.cancel");
    wait(&mut h, "stopped", |h| acp(h).is_none());
    wait(&mut h, "its adapter ended", |h| jobs_of(h, &session).is_empty());
    assert!(said(&h, "Codex: stopped"), "{}", h.buffer("Messages"));
    let text = thread_text(&mut h, thread_of(&session));
    assert!(text.contains("Codex ended."), "{text}");
    assert!(text.contains("Retry (new session)"), "{text}");
    assert!(text.ends_with("for later"), "{text}");
}

fn start_in_background(h: &mut Harness) {
    use ned_core::buffer::{BufferKind, BufferSpec};

    run(h, "agents.new_here");
    wait(h, "folder question", |h| h.screen().contains("Let Codex"));
    h.update(|cx| {
        let ed = cx.editor();
        let view = ned_core::list::target::selected_window(ed).expect("source window");
        let other = ed.create_buffer(BufferSpec::new("other", BufferKind::Scratch));
        ed.show_buffer(view, other);
    });
    answer_trust(h, "y");
}

#[test]
fn a_background_login_waits_for_a_visit_and_leaves_point_in_the_draft() {
    let Some(mut h) = harness(&["--scenario", "auth-agent"]) else {
        return;
    };
    start_in_background(&mut h);
    let session = wait_state(&mut h, AgentState::Blocked);
    assert!(!h.screen().contains("Log in now?"));
    h.type_text("notes");
    assert_eq!(h.buffer("other"), "notes");
    let b = thread_of(&session);
    let name = h.update(|cx| session.name(cx.editor()));
    h.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let end = ed.buffers.get(b).expect("conversation").text().len();
        cx.edit(b).expect("draft").insert(end, "first").expect("typed");
    });
    run(&mut h, "agents.next_waiting");
    assert!(h.screen().contains("Waiting for Codex login"));
    assert!(!h.screen().contains("Log in now?"));
    h.keys("C-e C-c C-c");
    assert!(thread_text(&mut h, b).contains("Queued: first"));
    h.advance(Duration::from_millis(200)).type_text("next");
    h.advance(Duration::from_millis(600));
    assert!(thread_text(&mut h, b).ends_with("next"));
    assert!(!h.screen().contains("Log in now?"));
    h.keys("DEL DEL DEL DEL").advance(Duration::from_millis(499));
    assert!(!h.screen().contains("Log in now?"));
    h.advance(Duration::from_millis(1));
    wait(&mut h, "login question", |h| h.screen().contains("Log in now?"));
    h.advance(Duration::from_millis(500)).keys("M-y");
    wait(&mut h, "queued question sent", |h| {
        h.buffer(&name).contains("You said: first")
    });
    h.type_text("explain");
    assert!(thread_text(&mut h, b).ends_with("\nexplain"));
}

#[test]
fn typing_with_a_login_question_open_keeps_the_whole_draft_and_the_queued_prompt() {
    let Some(mut h) = harness(&["--scenario", "auth-agent"]) else {
        return;
    };
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    h.type_text("first").keys("C-c C-c");
    let session = wait_state(&mut h, AgentState::Blocked);
    let b = thread_of(&session);
    let name = h.update(|cx| session.name(cx.editor()));
    h.advance(Duration::from_millis(499));
    assert!(!h.screen().contains("Log in now?"));
    // A built frame may still be waiting for the UI when its first key arrives.
    h.hold_snapshots(true)
        .advance(Duration::from_millis(1))
        .advance(REST);
    h.keys("n").hold_snapshots(false);
    assert!(thread_text(&mut h, b).ends_with("Queued: first\nn"));
    h.keys("DEL").advance(REST);
    wait(&mut h, "login question", |h| h.screen().contains("Log in now?"));
    read_question(&mut h).keys("n");
    assert!(thread_text(&mut h, b).ends_with("Queued: first\nn"));
    h.advance(REST).advance(REST).type_text("ext");
    assert!(thread_text(&mut h, b).ends_with("Queued: first\nnext"));
    assert!(!h.screen().contains("Log in now?"));
    assert!(thread_text(&mut h, b).contains("agents.answer"));
    run(&mut h, "agents.answer");
    h.advance(REST);
    wait(&mut h, "login offered again", |h| {
        h.screen().contains("Log in now?")
    });
    read_question(&mut h).keys("M-y");
    wait(&mut h, "queued prompt sent", |h| {
        h.buffer(&name).contains("You said: first")
    });
    assert!(thread_text(&mut h, b).ends_with("\nnext"));
}

#[test]
fn submitting_a_single_letter_with_login_open_queues_the_letter() {
    let Some(mut h) = harness(&["--scenario", "auth-agent"]) else {
        return;
    };
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    h.advance(REST);
    wait(&mut h, "login question", |h| h.screen().contains("Log in now?"));
    read_question(&mut h).keys("n C-c C-c");
    let session = wait_state(&mut h, AgentState::Blocked);
    let b = thread_of(&session);
    assert!(thread_text(&mut h, b).contains("Queued: n"));
    h.advance(REST);
    wait(&mut h, "login question again", |h| {
        h.screen().contains("Log in now?")
    });
    read_question(&mut h).keys("M-y");
    let name = h.update(|cx| session.name(cx.editor()));
    wait(&mut h, "the single letter sent", |h| {
        h.buffer(&name).contains("You said: n")
    });
}

#[test]
fn backspace_in_a_displayed_login_picker_keeps_editing_the_draft() {
    let Some(mut h) = harness(&["--scenario", "auth-choice"]) else {
        return;
    };
    use_scheme(&mut h, "emacs");
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    let b = thread_of(&wait_state(&mut h, AgentState::Blocked));
    h.type_text("check x");
    run(&mut h, "agents.answer");
    h.advance(REST);
    wait(&mut h, "login methods", |h| {
        h.screen().contains("Log in to Codex with")
    });
    read_question(&mut h).keys("<backspace>").type_text("this");
    assert!(thread_text(&mut h, b).ends_with("check this"));
    assert!(!h.screen().contains("Log in to Codex with"));
}

#[test]
fn a_picker_in_another_frame_leaves_login_and_the_first_draft_letter_alone() {
    use ned_core::server;
    use ned_display::{InputEvent, UiMsg};

    let Some(mut h) = harness(&["--scenario", "auth-agent"]) else {
        return;
    };
    use_scheme(&mut h, "emacs");
    let (here, other) = h.update(|cx| {
        let here = cx.editor().focused_frame().expect("first frame");
        let other = server::open_new_frame(cx, server::Frontend::Gui, None).expect("second frame");
        assert!(server::focus_frame(cx.editor(), other));
        (here, other)
    });
    h.keys("C-x C-f");
    let picker = h.update(|cx| {
        let picker = ned_core::prompt::buffer::innermost(cx.editor(), other).expect("file picker");
        assert!(server::focus_frame(cx.editor(), here));
        picker
    });
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    let session = wait_state(&mut h, AgentState::Blocked);
    let b = thread_of(&session);
    h.advance(REST);
    wait(&mut h, "login question", |h| h.screen().contains("Log in now?"));
    read_question(&mut h)
        .keys("n")
        .send(UiMsg::Input(InputEvent::Focus {
            frame: other,
            focused: true,
        }));
    h.update(|cx| hub::cancel(cx, session.id)).expect("cancelled");
    wait(&mut h, "stopped", |h| acp(h).is_none());
    assert!(thread_text(&mut h, b).ends_with("\nn"));
    assert_eq!(
        h.update(|cx| ned_core::prompt::buffer::innermost(cx.editor(), other)),
        Some(picker)
    );
    h.keys("C-g");
}

#[test]
fn stopping_login_preserves_a_new_draft_and_leaves_the_queued_prompt_unsent() {
    for scheme in ["emacs", "ned-adv360"] {
        let Some(mut h) = harness(&[]) else { return };
        use_scheme(&mut h, scheme);
        let log = h.fixture().dir().join("login.jsonl");
        set_adapter(
            &mut h,
            &fake().expect("adapter"),
            &[
                "--scenario",
                "slow-auth",
                "--delay-ms",
                "5000",
                "--record",
                &log.to_string_lossy(),
            ],
        );
        run(&mut h, "agents.new_here");
        answer_trust(&mut h, "y");
        h.advance(REST);
        wait(&mut h, "login question", |h| h.screen().contains("Log in now?"));
        read_question(&mut h).keys("M-y");
        wait(&mut h, "authenticating", |h| said(h, "Codex: logging in"));
        let session = acp(&h).expect("logging in");
        let b = thread_of(&session);
        h.type_text("review this").keys("RET").type_text("keep my notes");
        let text = thread_text(&mut h, b);
        assert!(text.ends_with("Queued: review this\nkeep my notes"), "{text}");
        assert!(!text.contains("to stop)"), "{text}");
        run(&mut h, "agents.cancel");
        wait(&mut h, "login stopped", |h| {
            acp(h).is_none() && jobs_of(h, &session).is_empty()
        });
        assert!(thread_text(&mut h, b).ends_with("keep my notes"));
        assert!(!recorded(&log).iter().any(|msg| msg["method"] == "session/prompt"));
    }
}

#[test]
fn automatic_login_questions_accept_abort_without_a_second_stop_hint() {
    for (scenario, map, prompt) in [
        ("auth-choice", "picker", "Log in to Codex with"),
        ("auth-agent", "question:offer", "Log in now?"),
    ] {
        for (binding, expected) in [("q", "C-g"), ("C-q C-v", "C-g"), ("<f8>", "<f8>")] {
            let Some(mut h) = harness(&["--scenario", scenario]) else {
                return;
            };
            lua(
                &mut h,
                &format!("ned.keymap.set('{map}', '{binding}', ned.cmd.prompt.abort)"),
            );
            run(&mut h, "agents.new_here");
            answer_trust(&mut h, "y");
            h.advance(REST);
            wait(&mut h, "login question", |h| h.screen().contains(prompt));
            let session = acp(&h).expect("login");
            let text = thread_text(&mut h, thread_of(&session));
            assert!(!text.contains("to stop)"), "{map} {binding}: {text}");
            h.keys(expected);
            wait(&mut h, "login stopped", |h| {
                acp(h).is_none() && jobs_of(h, &session).is_empty()
            });
        }
    }
}

#[test]
fn the_agents_own_login_can_be_stopped_from_the_conversation() {
    let Some(mut h) = harness(&["--scenario", "slow-auth", "--delay-ms", "5000"]) else {
        return;
    };
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    h.advance(REST);
    wait(&mut h, "asked to log in", |h| h.screen().contains("Log in now?"));
    let session = acp(&h).expect("the session");
    h.advance(Duration::from_millis(499)).keys("M-y");
    assert!(h.screen().contains("Log in now?"));
    h.advance(Duration::from_millis(500)).keys("M-y");
    wait(&mut h, "announced", |h| said(h, "Codex: logging in"));
    assert!(thread_text(&mut h, thread_of(&session)).contains("Waiting for Codex login"));
    assert_eq!(session.state, AgentState::Blocked);
    assert_eq!(session.turn, 0);
    assert!(!thread_text(&mut h, thread_of(&session)).contains("to stop)"));
    run(&mut h, "agents.cancel");
    wait(&mut h, "stopped", |h| acp(h).is_none());
    wait(&mut h, "its adapter ended", |h| jobs_of(h, &session).is_empty());

    let fake = fake().expect("the fake");
    set_adapter(&mut h, &fake, &["--scenario", "auth-choice"]);
    lua(
        &mut h,
        "ned.opt.prompt.layout = 'inline'; ned.opt.prompt.inline_reveal = 'typing'",
    );
    run(&mut h, "agents.acp_retry");
    h.advance(REST);
    wait(&mut h, "login methods", |h| {
        h.screen().contains("Log in to Codex with")
    });
    let b = thread_of(&acp(&h).expect("session"));
    assert!(!thread_text(&mut h, b).contains("to stop)"));
    h.type_text("hi");
    assert!(thread_text(&mut h, b).ends_with("hi"));
    assert!(thread_text(&mut h, b).contains("agents.answer"));
    h.keys("DEL DEL").advance(REST);
    assert!(h.screen().contains("Log in to Codex with"));
    h.hold_snapshots(true).keys("RET RET").hold_snapshots(false);
    wait(&mut h, "revealed choices", |h| {
        h.screen().contains("Log in with the fake")
    });
    h.keys("RET").advance(REST);
    wait(&mut h, "asked to log in", |h| h.screen().contains("Log in now?"));
    h.keys("SPC y");
    assert!(thread_text(&mut h, b).ends_with(" y"));
    h.keys("DEL DEL").advance(REST);
    assert!(h.screen().contains("Log in now?"));
    h.advance(Duration::from_millis(500)).keys("M-y");
    wait_state(&mut h, AgentState::Idle);
}

#[test]
fn a_login_the_user_declines_starts_nothing_and_cancelling_closes_its_question() {
    let Some(mut h) = harness(&["--scenario", "auth-agent"]) else {
        return;
    };
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    h.advance(REST);
    wait(&mut h, "asked to log in", |h| h.screen().contains("Log in now?"));
    read_question(&mut h).keys("M-n");
    wait(&mut h, "declined", |h| {
        said(h, "Codex was not started: not logged in")
    });
    assert!(acp(&h).is_none());
    run(&mut h, "agents.acp_retry");
    h.advance(REST);
    wait(&mut h, "asked again", |h| h.screen().contains("Log in now?"));
    let id = acp(&h).expect("the session").id;
    h.update(|cx| hub::cancel(cx, id)).expect("cancelled");
    wait(&mut h, "stopped", |h| acp(h).is_none());
    wait(&mut h, "the question closed", |h| {
        !h.screen().contains("Log in now?")
    });
}

#[test]
fn a_terminal_login_runs_in_a_login_terminal_and_the_session_connects_again() {
    let Some(mut h) = harness(&[]) else { return };
    let marker = h.fixture().dir().join("logged-in");
    let fake = fake().expect("the fake");
    let marker_arg = marker.to_string_lossy().into_owned();
    set_adapter(
        &mut h,
        &fake,
        &["--scenario", "auth-required", "--marker", &marker_arg],
    );
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    let question = terminal_login_question(&mut h);
    assert!(
        question.contains("--scenario auth-required") && question.contains(&format!("--login {marker_arg}?")),
        "the question names the whole command: {question}"
    );
    h.advance(Duration::from_millis(500)).keys("M-y");
    let session = wait_state(&mut h, AgentState::Idle);
    assert!(marker.exists(), "the login ran");
    wait(&mut h, "the login's terminal closed", |h| {
        login_terminal(h).is_none()
    });
    let text = thread_text(&mut h, thread_of(&session));
    assert!(
        text.contains("Logged in.") && !text.contains("Starting "),
        "{text}"
    );
    assert!(said(&h, "Codex: ready"));
}

#[test]
fn a_failed_terminal_login_keeps_its_terminal_and_says_why() {
    let Some(mut h) = harness(&[]) else { return };
    let marker = h.fixture().dir().join("no-such-folder").join("logged-in");
    let fake = fake().expect("the fake");
    lua(
        &mut h,
        &format!(
            "ned.opt.agents.acp_adapters = {{ codex = {{
               command = {}, args = {{ '--scenario', 'auth-required', '--marker', {} }},
               env = {{ ACP_HOME = 'here' }}, label = 'Codex' }} }}",
            quoted(&fake.to_string_lossy()),
            quoted(&marker.to_string_lossy()),
        ),
    );
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    terminal_login_question(&mut h);
    h.advance(Duration::from_millis(500)).keys("M-y");
    let failed = wait_state(&mut h, AgentState::Error);
    assert_eq!(
        failed.reason.as_deref(),
        Some("the login failed: exited with code 2")
    );
    let (terminal, spec) = login_terminal(&h).expect("the login's terminal stays to read");
    let words: Vec<_> = spec.argv.iter().map(|word| word.to_string_lossy()).collect();
    assert_eq!(
        words[1..3],
        ["--scenario", "auth-required"],
        "the adapter's own arguments"
    );
    assert_eq!(words[words.len() - 2], "--login", "then the login's");
    assert!(
        spec.env
            .iter()
            .any(|(name, value)| name == "ACP_HOME" && value.as_deref() == Some(std::ffi::OsStr::new("here")))
    );
    assert!(
        h.update(|cx| hub::session_in(cx.editor(), terminal)).is_none(),
        "the login is no session of its own"
    );
}

#[test]
fn an_adapter_that_exits_leaves_a_failed_session_that_retry_replaces() {
    for edited in [false, true] {
        retry_after_exit(edited);
    }
}

fn retry_after_exit(edited: bool) {
    let Some(mut h) = harness(&["--scenario", "exit-before-init"]) else {
        return;
    };
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    let failed = wait_state(&mut h, AgentState::Error);
    assert!(
        failed
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("exited with code 3")),
        "{:?}",
        failed.reason
    );
    let b = thread_of(&failed);
    let text = thread_text(&mut h, b);
    assert!(!text.contains("Starting "), "{text}");
    assert!(
        text.contains("fake: broken before initialize"),
        "its last errors: {text}"
    );
    assert!(text.contains("Retry (new session)"), "{text}");
    run(&mut h, "agents.acp_log");
    let log = format!("{} ACP log", h.update(|cx| failed.name(cx.editor())));
    wait(&mut h, "the log", |h| {
        h.buffer(&log).contains("exited with code 3")
    });
    assert!(!h.buffer(&log).contains("fake: starting"));
    if edited {
        run(&mut h, "buffer.read_only_toggle");
        h.type_text("annotation");
        run(&mut h, "buffer.read_only_toggle");
        assert!(h.buffer(&log).contains("annotation"));
    }
    let before = h.buffer(&log);
    h.update(|cx| ned_term::placement::show(cx, b, manager::Placement::Window));
    let fake = fake().expect("the fake");
    set_adapter(&mut h, &fake, &[]);
    run(&mut h, "agents.acp_retry");
    let again = wait_state(&mut h, AgentState::Idle);
    assert_ne!(again.id, failed.id, "a new session");
    assert_eq!(again.surface, Surface::Acp(b), "in the same buffer");
    let text = thread_text(&mut h, b);
    assert!(
        !text.contains("Starting ") && !text.contains("Retry (new session)"),
        "{text}"
    );
    assert!(text.contains("fake: broken before initialize"), "{text}");
    run(&mut h, "agents.acp_log");
    if edited {
        wait(&mut h, "a separate log", |h| h.screen().contains("session/new"));
        assert_eq!(h.buffer(&log), before);
        return;
    }
    wait(&mut h, "the new log", |h| h.buffer(&log).contains("session/new"));
    assert!(!h.buffer(&log).contains("exited with code 3"));
}

#[test]
fn a_program_that_is_not_installed_says_how_to_go_on() {
    let Some(mut h) = harness(&[]) else { return };
    set_adapter(&mut h, Path::new("no-such-codex-acp"), &[]);
    let program = quoted(&fake().expect("fake").to_string_lossy());
    lua(
        &mut h,
        &format!(
            "ned.opt.prompt.layout = 'list'
                  ned.opt.agents.choose = true
                  ned.opt.agents.executables = {{ codex = {program} }}"
        ),
    );
    run(&mut h, "agents.new_here");
    wait(&mut h, "offered Codex", |h| h.screen().contains("codex"));
    h.keys("RET");
    answer_trust(&mut h, "y");
    let failed = wait_state(&mut h, AgentState::Error);
    let text = thread_text(&mut h, thread_of(&failed));
    assert!(
        text.contains("Install no-such-codex-acp, or take codex out of agents.use_acp"),
        "{text}"
    );
    h.update(|cx| hub::kill(cx, failed.id)).expect("killed");
    assert!(acp(&h).is_none());
}

#[test]
fn killing_the_session_or_its_buffer_ends_the_adapter() {
    let Some(mut h) = harness(&[]) else { return };
    let first = start(&mut h);
    assert_eq!(jobs_of(&h, &first).len(), 1);
    h.update(|cx| hub::kill(cx, first.id)).expect("killed");
    wait(&mut h, "its adapter ended", |h| jobs_of(h, &first).is_empty());
    wait(&mut h, "the session ended", |h| acp(h).is_none());
    assert!(
        !said(&h, "signal"),
        "a kill is no failure: {}",
        h.buffer("Messages")
    );
    let b = thread_of(&first);
    assert!(
        h.update(|cx| cx.editor().buffers.get(b).is_some()),
        "the thread stays to read and copy"
    );
    run(&mut h, "agents.new_here");
    let second = wait_state(&mut h, AgentState::Idle);
    let b = thread_of(&second);
    for (answer, gone) in [("n", false), ("y", true)] {
        run(&mut h, "buffer.kill_current");
        wait(&mut h, "asked", |h| h.screen().contains("Kill agent"));
        h.keys(answer);
        h.settle();
        assert_eq!(h.update(|cx| cx.editor().buffers.get(b).is_none()), gone);
    }
    wait(&mut h, "its adapter ended", |h| jobs_of(h, &second).is_empty());
    assert!(acp(&h).is_none());
}

#[test]
fn a_hidden_thread_opens_at_the_prompt_in_a_new_tab_and_shows_its_log() {
    let Some(mut h) = harness(&[]) else { return };
    start_in_background(&mut h);
    let session = wait_state(&mut h, AgentState::Idle);
    assert!(h.update(|cx| cx.editor().view_showing(thread_of(&session)).is_none()));
    let thread = h.update(|cx| session.name(cx.editor()));
    lua(
        &mut h,
        &format!("ned.tab.new {{ buffer = ned.buffer.get({}) }}", quoted(&thread)),
    );
    h.type_text("draft");
    assert_eq!(h.buffer(&thread), "\ndraft");
    run(&mut h, "agents.acp_log");
    let name = format!("{thread} ACP log");
    wait(&mut h, "the log", |h| h.buffer(&name).contains("initialize"));
    assert!(h.buffer(&name).contains("session/new"), "{}", h.buffer(&name));
}

#[test]
fn lua_no_longer_reports_as_acp() {
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let error = lua(
        &mut h,
        "local agent = ned.agents.external { kind = 'claude', native_id = 'outside' }
         return tostring(select(2, pcall(function() agent:report { state = 'idle', source = 'acp' } end)))",
    );
    assert!(
        error
            .as_str()
            .is_some_and(|e| e.contains("no reporting source `acp`")),
        "{error:?}"
    );
}

#[test]
fn the_mcp_entry_runs_ned_by_its_path_with_a_token_of_the_session() {
    let Some(mut h) = harness(&[]) else { return };
    let started = ext::call(&mut h, "api", "start", Vec::new()).expect("the API server");
    let Value::Map(endpoint) = started else {
        panic!("{started:?}")
    };
    if endpoint.get("cli").and_then(Value::as_str).is_none() {
        eprintln!("skipped: the thin client is not built (cargo build -p ned)");
        return;
    }
    let record = h.fixture().dir().join("mcp.jsonl");
    let fake = fake().expect("the fake");
    set_adapter(&mut h, &fake, &["--record", &record.to_string_lossy()]);
    let session = start(&mut h);
    let new = recorded(&record)
        .into_iter()
        .find(|message| message["method"] == "session/new")
        .expect("session/new");
    let [server] = new["params"]["mcpServers"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    else {
        panic!("{new}")
    };
    assert!(
        server["command"]
            .as_str()
            .is_some_and(|c| Path::new(c).is_absolute()),
        "{server}"
    );
    assert_eq!(server["args"], serde_json::json!(["mcp"]));
    let token = server["env"][0]["value"].as_str().expect("a token");
    assert_eq!(server["env"][0]["name"], "NED_TOKEN");
    let grant = h
        .core()
        .read(|r| identity::roles(r.editor()))
        .ok()
        .flatten()
        .and_then(|roles| roles.grant(token))
        .expect("a live token");
    assert_eq!(grant.session, Some(session.id));
    run(&mut h, "agents.acp_log");
    let log = format!("{} ACP log", h.update(|cx| session.name(cx.editor())));
    wait(&mut h, "the log", |h| h.buffer(&log).contains("NED_TOKEN"));
    assert!(!h.buffer(&log).contains(token), "the log keeps the token out");
    let b = thread_of(&session);
    h.update(|cx| cx.editor().kill_buffer(b));
    let revoked = h
        .core()
        .read(|r| identity::roles(r.editor()))
        .ok()
        .flatten()
        .is_some_and(|roles| roles.grant(token).is_none());
    assert!(revoked, "the token goes with the session");
}
