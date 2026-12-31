// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The replay fixture sends history before the load reply. Restoring it must not start a new session.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the harness reads the fake's record outside the core"
)]

mod acp;

use std::path::PathBuf;
use std::time::Duration;

use acp::*;
use ned_agents::hub;
use ned_agents::review::checkpoint::session_key;
use ned_agents::session::AgentState;
use ned_app::headless::{Harness, HarnessOpts};
use ned_core::runtime::feed::InputFeed;
use ned_core::session::doc::SessionDoc;
use ned_core::session::restore;
use serde_json::{Value as Json, json};

fn recording(h: &mut Harness) -> PathBuf {
    let record = h.fixture().dir().join("load.jsonl");
    let args = ["--scenario", "load-replay", "--record", &record.to_string_lossy()];
    set_adapter(h, &fake().expect("the fake"), &args);
    record
}

fn with_saved_agent(scheme: &str) -> Option<Harness> {
    let mut h = harness_with(
        &["--scenario", "load-replay"],
        HarnessOpts {
            cols: 160,
            ..HarnessOpts::default()
        },
    )?;
    let mut doc = capture(&h);
    start(&mut h);
    let mut second = capture(&h)
        .buffers
        .into_iter()
        .find(|b| b.kind == "agent")
        .expect("agent");
    second.name = "saved-agent".into();
    second.data["sessionId"] = json!("second");
    doc.buffers.push(second);
    restore_doc(&mut h, &doc);
    use_scheme(&mut h, scheme);
    Some(h)
}

fn select_saved(h: &mut Harness) {
    lua(
        h,
        "local at = assert(ned.buffer.current():text():find('saved-agent', 1, true))
         ned.view.current():set_selections({ at - 1 })",
    );
    h.settle();
}

// Finish the restore from elsewhere while the selected list still holds the saved ID.
fn restore_selected(h: &mut Harness) {
    select_saved(h);
    let saved = h.update(|cx| cx.editor().buffers.by_name("saved-agent").expect("placeholder"));
    let _ = h.run("restore selected", move |core| async move {
        restore::materialize(&core, saved).await.expect("materialized")
    });
}

#[test]
fn live_sends_the_selection_to_the_conversation_that_replaced_the_saved_row() {
    for scheme in ["emacs", "ned-adv360"] {
        let Some(mut h) = with_saved_agent(scheme) else {
            return;
        };
        lua(
            &mut h,
            "ned.buffer.current():replace(0, 0, 'private')
             ned.window.current():set_selections({{ mark = 0, head = 7 }}, { region = 'active' })
             ned.spawn(function() ned.command.run('live.side_focus') end)",
        );
        restore_selected(&mut h);
        wait(&mut h, "loaded", |h| {
            h.buffer("saved-agent").contains("I will look")
                && h.core()
                    .read(|r| {
                        hub::sessions(r.editor())
                            .iter()
                            .all(|s| s.state == AgentState::Idle)
                    })
                    .expect("sessions")
        });
        lua(
            &mut h,
            "ned.spawn(function() ned.command.run('live.send_selection') end)",
        );
        wait(&mut h, "attachment", |h| said(h, "attached to the next prompt"));
        let doc = capture(&h);
        let recipients: Vec<_> = doc
            .buffers
            .iter()
            .filter(|b| b.data["attached"].is_array())
            .map(|b| b.name.as_str())
            .collect();
        assert_eq!(recipients, ["saved-agent"]);
    }
}

#[test]
fn cancelling_a_restoring_row_after_it_moves_leaves_the_other_turn_alone() {
    for scheme in ["emacs", "ned-adv360"] {
        let Some(mut h) = with_saved_agent(scheme) else {
            return;
        };
        let first = acp(&h).expect("first conversation");
        let name = h.update(|cx| first.name(cx.editor()));
        lua(
            &mut h,
            &format!(
                "ned.window.current():set_buffer(ned.buffer.get({}))",
                quoted(&name)
            ),
        );
        run(&mut h, "agents.ask");
        h.type_text("/script cancel-ok").keys("C-c C-c");
        wait(&mut h, "working", |h| h.buffer(&name).contains("\n  working\n"));
        set_adapter(
            &mut h,
            &fake().expect("the fake"),
            &["--scenario", "slow-init", "--delay-ms", "60000"],
        );
        run(&mut h, "agents.list");
        h.advance(Duration::from_millis(20));
        restore_selected(&mut h);
        wait(&mut h, "newer working row first", |h| {
            let rows = h.buffer("agents");
            matches!((rows.find("saved-agent"), rows.find(&name)), (Some(b), Some(a)) if b < a)
        });
        h.keys("c");
        wait(&mut h, "second startup cancelled", |h| {
            h.core()
                .read(|r| hub::sessions(r.editor()).len() == 1)
                .expect("sessions")
        });
        let remaining = acp(&h).expect("still working");
        assert_eq!(remaining.id, first.id);
        assert_eq!(remaining.state, AgentState::Working);
    }
}

#[test]
fn visiting_a_restored_draft_in_another_space_leaves_no_agents_popup_behind() {
    for (scheme, here) in [("emacs", "RET"), ("ned-adv360", "i")] {
        let Some(mut h) = with_saved_agent(scheme) else {
            return;
        };
        lua(
            &mut h,
            "ned.opt.session.resume_agents = false
             ned.opt.live.follow = true",
        );
        run(&mut h, "live.side_focus");
        select_saved(&mut h);
        h.keys("RET");
        wait(&mut h, "disconnected thread", |h| {
            h.buffer("saved-agent").contains("Reconnect")
        });
        lua(
            &mut h,
            "assert(ned.buffer.current().name == 'saved-agent')
             original = ned.space.current().name
             ned.space.switch('other')",
        );
        run(&mut h, "agents.list");
        select_saved(&mut h);
        h.keys(here);
        lua(
            &mut h,
            "assert(ned.space.current().name == original)
             assert(ned.buffer.current().name == 'saved-agent')",
        );
        assert!(!said(&h, "no such window"));
        run(&mut h, "live.back");
        lua(
            &mut h,
            "assert(ned.space.current().name == 'other')
             for _, w in ipairs(ned.window.list()) do assert(w.buffer.name ~= 'agents') end",
        );
    }
}

fn loaded(h: &mut Harness, record: PathBuf, expected: &str) -> Json {
    let session = wait_state(h, AgentState::Idle);
    let name = h.update(|cx| session.name(cx.editor()));
    wait(h, "replayed answer", |h| {
        h.buffer(&name).contains("I will look") && h.buffer(&name).contains("It fails")
    });
    let text = thread_text(h, thread_of(&session));
    assert!(
        text.contains("It fails\n\nFix the login\n\n  I will look\n"),
        "{text}"
    );
    assert_eq!(text.matches("\nFix the login\n").count(), 1, "{text}");
    assert_eq!(text.matches("I will look").count(), 1, "{text}");
    assert!(!text.contains("not here"), "{text}");
    let calls = recorded(&record);
    assert!(!calls.iter().any(|m| m["method"] == "session/new"));
    let load = calls
        .iter()
        .find(|m| m["method"] == "session/load")
        .expect("session/load");
    assert_eq!(load["params"]["sessionId"], expected);
    load["params"].clone()
}

fn edit_offline(mut doc: SessionDoc, reader: usize) -> SessionDoc {
    let saved = doc.buffers.iter().find(|b| b.kind == "agent").expect("agent");
    let start = usize::try_from(saved.data["draftStart"].as_u64().expect("draft boundary")).expect("offset");
    let line = saved.data["draftLine"].clone();
    let layout = &mut doc.frames[0].tabs[0].layout;
    layout.selected = 1;
    let mut windows = layout.windows_mut();
    windows[0].selections = vec![(reader, None)];
    windows[0].top_line = 2;
    windows[1].selections = vec![(start + 8, None)];

    let mut h = harness(&[]).expect("offline editor");
    lua(&mut h, "ned.opt.session.resume_agents = false");
    restore_doc(&mut h, &doc);
    lua(&mut h, "ned.tab.select(1)");
    wait(&mut h, "offline thread", |h| h.screen().contains("Reconnect"));
    h.type_text("new ");
    lua(&mut h, "ned.tab.select(2)");
    let mut doc = capture(&h);
    let saved = doc.buffers.iter().find(|b| b.kind == "agent").expect("offline");
    assert_eq!(saved.data["draftStart"], start);
    assert_eq!(saved.data["draftLine"], line);
    assert_eq!(saved.data["draft"], "and the new tests");
    let windows = doc.frames[0].tabs[0].layout.windows_mut();
    assert_eq!(windows[0].selections, [(reader, None)]);
    assert_eq!(windows[0].top_line, 2);
    assert_eq!(windows[1].selections, [(start + 12, None)]);
    doc
}

#[test]
fn a_restored_tab_loads_on_show_with_todays_adapter_and_keeps_the_draft() {
    let Some(mut h) = harness(&["--scenario", "load-replay"]) else {
        return;
    };
    let work = ned_platform::test_tools::Scratch::with_prefix("acp-restore").expect("folder");
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("scratch").expect("scratch");
        ed.buffers.get_mut(b).expect("scratch").dir = work.to_path_buf();
    });
    let new = start(&mut h);
    assert!(!thread_text(&mut h, thread_of(&new)).contains("wrong thread"));
    h.type_text("Fix the login").keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    h.type_text("and the tests");
    run(&mut h, "window.split_right");
    lua(
        &mut h,
        "ned.tab.new { name = 'notes', buffer = ned.buffer.get('scratch') }",
    );
    let doc = capture(&h);
    drop(h);
    let reader = "\nFix the login\n\n  I will ".len();
    let mut doc = edit_offline(doc, reader);
    let data = &mut doc
        .buffers
        .iter_mut()
        .find(|b| b.kind == "agent")
        .expect("agent")
        .data;
    assert_eq!(data["acp"], "codex");
    assert_eq!(data["sessionId"], "fake-session-1");
    data["sessionId"] = json!("project:branch/7.1");
    assert_eq!(data["draft"], "and the new tests");
    assert!(data.get("argv").is_none());
    data["argv"] = json!(["no-such-command"]);

    // Exit can start while a detached restoration is still checking the folder.
    {
        let mut h = harness(&[]).expect("the exiting editor");
        let record = recording(&mut h);
        restore_doc(&mut h, &doc);
        lua(&mut h, "ned.tab.select(1)");
        wait(&mut h, "trust question", |h| h.screen().contains("Let Codex"));
        h.update(ned_core::server::exit_begun);
        answer_trust(&mut h, "y");
        wait(&mut h, "stopped thread", |h| h.screen().contains("Reconnect"));
        assert!(acp(&h).is_none() && !record.exists());
        h.update(ned_core::server::exit_declined);
        run(&mut h, "agents.acp_retry");
        loaded(&mut h, record, "project:branch/7.1");
    }

    let mut h = harness(&[]).expect("online editor");
    let record = recording(&mut h);
    lua(
        &mut h,
        "local adapters = ned.opt.agents.acp_adapters
         adapters.codex.settings = { model = 'slow' }
         ned.opt.agents.acp_adapters = adapters",
    );
    restore_doc(&mut h, &doc);
    assert!(acp(&h).is_none() && !record.exists());
    lua(&mut h, "ned.tab.select(1)");
    answer_trust(&mut h, "y");
    let params = loaded(&mut h, record, "project:branch/7.1");
    assert_eq!(params["cwd"], json!(work.to_path_buf()));
    let b = thread_of(&acp(&h).expect("restored"));
    let text = thread_text(&mut h, b);
    assert!(text.ends_with("\nFast\nand the new tests"), "{text}");
    let mut replayed = capture(&h);
    let windows = replayed.frames[0].tabs[0].layout.windows_mut();
    assert_eq!(windows[0].selections, [(reader, None)]);
    assert_eq!(windows[1].selections, [(text.len() - "tests".len(), None)]);
    h.keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
}

#[test]
fn resuming_after_a_new_conversation_keeps_the_finished_review_in_its_checkout() {
    use ned_app::headless::ext::git;

    let Some(mut h) = harness(&["--scenario", "load-replay"]) else {
        return;
    };
    let fixture = git::call(&mut h, "fixture", vec!["demo".into(), "clean".into()]).expect("project");
    let project = PathBuf::from(fixture.as_str().expect("project path"));
    git::fixture_step(&h, &project, &["worktree", "add", "-q", "--detach", "../side"])
        .expect("linked checkout");
    let side = project.with_file_name("side");
    // The listing adapter returns its working directory as the conversation's project.
    h.core()
        .services()
        .env
        .set_user_var("HOME", Some(project.as_os_str().to_owned()));
    lua(
        &mut h,
        "ned.opt.prompt.layout = 'list'
         ned.opt.agents.use_acp = { 'codex' }",
    );
    let resume = |h: &mut Harness| {
        run(h, "agents.resume");
        wait(h, "the old conversation", |h| {
            h.screen().contains("Fix the login")
        });
        h.type_text("login").keys("RET");
    };
    resume(&mut h);
    answer_trust(&mut h, "y");
    let session = wait_state(&mut h, AgentState::Idle);
    lua(
        &mut h,
        &format!(
            "agent = assert(ned.agents.current())
         side = {}
         ned.spawn(function()
           ned.checkpoint.create {{ session = agent }}
           ned.checkpoint.create {{ session = agent, path = side }}
         end)",
            quoted(&side.to_string_lossy())
        ),
    );
    wait(&mut h, "both checkouts", |h| {
        acp(h).is_some_and(|s| s.checkpoints.len() == 2)
    });
    std::fs::write(side.join("accepted.txt"), "already accepted\n").expect("first change");
    lua(
        &mut h,
        "ned.spawn(function() ned.review.open { session = agent, path = side } end)",
    );
    wait(&mut h, "the linked change", |h| {
        h.screen().contains("already accepted")
    });
    run(&mut h, "review.finish");
    wait(&mut h, "finished review", |h| {
        said(h, "Reviewed: checkpoint 2 taken")
    });
    std::fs::write(side.join("later.txt"), "only this change\n").expect("later change");
    lua(&mut h, "ned.window.current():set_buffer(agent:buffer())");
    run(&mut h, "agents.new_conversation");
    wait(&mut h, "a fresh conversation", |h| {
        acp(h).is_some_and(|s| s.id != session.id && s.state == AgentState::Idle)
    });
    resume(&mut h);
    wait(&mut h, "reopened", |h| h.screen().contains("I will look"));
    run(&mut h, "agents.review");
    wait(&mut h, "the later change", |h| {
        h.screen().contains("only this change")
    });
    let text = lua(&mut h, "return ned.buffer.current():text()");
    assert!(!text.as_str().expect("the review").contains("accepted.txt"));
}

#[test]
fn resume_lists_terminal_and_acp_rows_past_an_empty_page_and_opens_the_pick() {
    let Some(mut h) = harness_with(
        &[],
        HarnessOpts {
            cols: 180,
            ..HarnessOpts::default()
        },
    ) else {
        return;
    };
    let record = recording(&mut h);
    lua(
        &mut h,
        "ned.opt.prompt.layout = 'list'; ned.opt.agents.use_acp = { 'missing1', 'codex', 'missing2' }",
    );
    let dir = h.fixture().dir().join("repo");
    h.update(|cx| ned_agents::hub::register_external(cx, "claude", "term-1", Some(dir)));
    run(&mut h, "agents.resume");
    wait(&mut h, "both rows", |h| {
        h.screen().contains("term-1") && h.screen().contains("Fix the login")
    });
    wait(&mut h, "both listing errors", |h| {
        h.screen().contains("missing1:") && h.screen().contains("missing2:")
    });
    wait(&mut h, "listing finished", |h| {
        h.core().services().jobs.list().is_empty()
    });
    assert!(!h.screen().contains("Duplicate"));
    let calls = recorded(&record);
    let pages: Vec<_> = calls.iter().filter(|m| m["method"] == "session/list").collect();
    assert_eq!(pages.len(), 2, "a repeated cursor ends the listing");
    assert_eq!(pages[1]["params"]["cursor"], "two");
    assert!(acp(&h).is_none(), "listing opened no conversation");
    h.type_text("login").keys("RET");
    answer_trust(&mut h, "y");
    let params = loaded(&mut h, record, "saved-1");
    assert_eq!(params["cwd"], calls[0]["cwd"]);
    let session = acp(&h).expect("reopened");
    assert_eq!(session.native_id.as_deref(), Some("saved-1"));
    assert!(session.resume.is_none());
    let name = h.update(|cx| session.name(cx.editor()));
    h.keys("M-p");
    assert!(h.buffer(&name).ends_with("Fix the login"));
    run(&mut h, "composer.next");
    run(&mut h, "agents.insert_reply");
    wait(&mut h, "the replayed reply", |h| {
        h.buffer(&name).ends_with("\nI will look")
    });
    h.keys("C-c C-k").type_text("/script text").keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    wait(&mut h, "continued answer", |h| {
        h.buffer(&name)
            .contains("I will look\n\n/script text\n\n  Hello, world\n")
    });
    run(&mut h, "agents.insert_reply");
    wait(&mut h, "only the live reply", |h| {
        h.buffer(&name).ends_with("\nHello, world")
    });

    h.keys("C-c C-k").type_text("/new").keys("RET");
    let fresh = wait_state(&mut h, AgentState::Idle);
    assert_ne!(fresh.id, session.id);
    assert_eq!(thread_of(&fresh), thread_of(&session));
    let empty = thread_text(&mut h, thread_of(&fresh));
    assert!(
        !empty.contains("I will look") && !empty.contains("It fails"),
        "{empty}"
    );
    run(&mut h, "agents.resume");
    wait(&mut h, "the old session", |h| {
        h.screen().contains("Fix the login")
    });
    h.type_text("login").keys("RET");
    wait(&mut h, "both old replies in another buffer", |h| {
        let screen = h.screen();
        screen.contains("I will look") && screen.contains("It fails")
    });
    assert_eq!(thread_text(&mut h, thread_of(&fresh)), empty);
}

#[test]
fn reopening_a_closed_thread_restores_its_chosen_effort_and_mode() {
    let Some(mut h) = harness(&["--scenario", "claude-options"]) else {
        return;
    };
    lua(
        &mut h,
        "ned.opt.prompt.layout = 'list'; ned.opt.agents.use_acp = { 'codex' }",
    );
    let first = start(&mut h);
    let name = h.update(|cx| first.name(cx.editor()));
    run(&mut h, "agents.change_setting");
    wait(&mut h, "settings", |h| h.screen().contains("Change setting"));
    h.type_text("Effort").keys("RET");
    wait(&mut h, "effort", |h| h.screen().contains("Effort (Xhigh)"));
    h.type_text("Low").keys("RET");
    wait(&mut h, "low", |h| h.buffer(&name).contains("Low · Auto"));
    run(&mut h, "agents.next_mode");
    wait(&mut h, "plan", |h| h.buffer(&name).contains("Low · Plan"));
    h.update(|cx| cx.editor().kill_buffer(thread_of(&first)));
    wait(&mut h, "closed", |h| acp(h).is_none());
    run(&mut h, "agents.resume");
    wait(&mut h, "the saved session", |h| {
        h.screen().contains("Fix the login")
    });
    h.type_text("login").keys("RET");
    wait(&mut h, "reopening", |h| {
        acp(h).is_some() || h.screen().contains("Let Codex and other ACP agents")
    });
    if acp(&h).is_none() {
        answer_trust(&mut h, "y");
    }
    let resumed = wait_state(&mut h, AgentState::Idle);
    assert!(thread_text(&mut h, thread_of(&resumed)).contains("Low · Plan"));
}

#[test]
#[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
fn a_stopped_thread_frees_the_terminal_row_and_a_running_terminal_wins_a_late_pick() {
    use ned_agents::hub;
    use ned_term::manager::Placement;

    let Some(mut h) = harness(&["--scenario", "claude-options"]) else {
        return;
    };
    lua(
        &mut h,
        "ned.opt.prompt.layout = 'list'; ned.opt.agents.use_acp = { 'codex' }",
    );
    let first = start(&mut h);
    h.type_text("/script exit-mid-prompt").keys("C-c C-c");
    wait_state(&mut h, AgentState::Error);
    let dir = h.fixture().dir().to_path_buf();
    h.update(|cx| hub::register_external(cx, "codex", "saved-1", Some(dir.clone())));
    run(&mut h, "agents.resume");
    wait(&mut h, "both rows", |h| {
        let screen = h.screen();
        screen.contains("outside ned") && screen.contains("Fix the login")
    });
    let program = fake().expect("fake").into_os_string();
    let terminal = h.update(|cx| {
        let id = hub::start(
            cx,
            hub::AgentSpec {
                kind: "codex".into(),
                argv: vec![program, "--sleep-ms".into(), "60000".into()],
                cwd: dir,
                project: None,
                placement: Placement::Hidden,
            },
        )
        .expect("terminal");
        hub::link_native(cx, id, "saved-1");
        id
    });
    h.type_text("login").keys("RET");
    wait(&mut h, "running terminal", |h| said(h, "is already running"));
    assert_eq!(acp(&h).expect("stopped thread").id, first.id);
    h.update(|cx| {
        let ed = cx.editor();
        let view = ned_core::list::target::selected_window(ed).expect("focused terminal");
        assert_eq!(hub::session_in(ed, ed.views[view].buffer), Some(terminal));
        hub::kill(cx, terminal).expect("stop terminal");
    });
}

#[test]
fn quitting_resume_stops_an_adapter_that_has_not_answered() {
    let Some(mut h) = harness(&["--scenario", "slow-init", "--delay-ms", "60000"]) else {
        return;
    };
    // Harness::keys waits for the first batch of candidates. Quit from the core before it arrives.
    h.keys("M-x").type_text("agents.resume");
    let input = h
        .update(|cx| cx.editor().ext.get::<InputFeed>().cloned())
        .expect("input feed");
    h.run("quit during listing", move |core| async move {
        input.keys("RET").expect("resume");
        while !core
            .services()
            .jobs
            .list()
            .iter()
            .any(|job| job.owner == ned_proc::Owner::Feature("acp"))
        {
            core.idle().await;
        }
        input.keys("C-g").expect("quit");
    })
    .expect("quit while the adapter was listing");
    assert!(h.update(|cx| cx.editor().prompts.is_empty()));
    wait(&mut h, "adapter stopped", |h| {
        h.core().services().jobs.list().is_empty()
    });
    assert!(acp(&h).is_none());
}

#[test]
fn an_empty_load_keeps_a_completed_reply_but_discards_a_failed_turn() {
    let Some(mut h) = harness(&["--scenario", "options"]) else {
        return;
    };
    let session = start(&mut h);
    let key = h.update(|cx| session_key(cx.editor(), session.id)).expect("key");
    let name = h.update(|cx| session.name(cx.editor()));
    h.type_text("/script text").keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    h.update(|cx| ned_agents::hub::kill(cx, session.id))
        .expect("kill");
    wait(&mut h, "stopped", |h| acp(h).is_none());
    let doc = capture(&h);
    let saved = doc.buffers.iter().find(|b| b.kind == "agent").expect("stopped");
    assert_eq!(saved.data["stopped"], true);
    run(&mut h, "agents.acp_retry");
    let reopened = wait_state(&mut h, AgentState::Idle);
    assert_eq!(
        h.update(|cx| session_key(cx.editor(), reopened.id))
            .expect("reopened key"),
        key
    );
    run(&mut h, "agents.insert_reply");
    wait(&mut h, "completed reply", |h| {
        h.buffer(&name).ends_with("\nHello, world")
    });
    h.keys("C-c C-k")
        .type_text("/script exit-mid-prompt")
        .keys("C-c C-c");
    wait(&mut h, "lost", |h| h.buffer(&name).contains("Reconnect"));
    h.type_text("keep draft");
    run(&mut h, "agents.acp_retry");
    wait_state(&mut h, AgentState::Idle);
    let text = thread_text(&mut h, thread_of(&session));
    assert_eq!(text.matches("Hello, world").count(), 1, "{text}");
    assert!(
        text.ends_with("\nkeep draft")
            && !text.contains("exit-mid-prompt")
            && !text.contains("partial")
            && !text.contains("Reconnect"),
        "{text}"
    );
}

#[test]
fn a_malformed_load_never_opens_the_session() {
    let Some(mut h) = harness(&["--scenario", "bad-load"]) else {
        return;
    };
    let session = start(&mut h);
    h.update(|cx| ned_agents::hub::kill(cx, session.id))
        .expect("kill");
    wait(&mut h, "stopped", |h| acp(h).is_none());
    h.type_text("not sent");
    run(&mut h, "agents.acp_retry");
    wait_state(&mut h, AgentState::Error);
    let text = thread_text(&mut h, thread_of(&session));
    assert!(
        text.contains("answer to session/load") && !text.contains("Starting ") && text.ends_with("not sent"),
        "{text}"
    );
}

#[test]
fn retry_after_a_lost_connection_loads_the_same_conversation_in_place() {
    let Some(mut h) = harness(&["--scenario", "load-replay"]) else {
        return;
    };
    let b = thread_of(&start(&mut h));
    let name = h.update(|cx| cx.editor().buffers.get(b).expect("thread").name().to_string());
    h.type_text("/script exit-mid-prompt").keys("C-c C-c");
    wait(&mut h, "connection lost", |h| {
        h.buffer(&name).contains("Reconnect")
    });
    h.type_text("continue");
    set_adapter(&mut h, &fake().expect("the fake"), &[]);
    run(&mut h, "agents.acp_retry");
    wait(&mut h, "reopen refused", |h| {
        h.buffer(&name).contains("cannot open a saved session")
    });
    let text = thread_text(&mut h, b);
    assert!(text.contains("partial") && text.ends_with("continue"), "{text}");
    assert_eq!(acp(&h).expect("failed reopen").state, AgentState::Error);
    let record = recording(&mut h);
    run(&mut h, "agents.acp_retry");
    loaded(&mut h, record, "fake-session-1");
    assert_eq!(thread_of(&acp(&h).expect("reconnected")), b);
    let text = thread_text(&mut h, b);
    assert!(!text.contains("partial") && text.ends_with("continue"), "{text}");
    assert!(!text.contains("Reconnect:"), "{text}");
    h.keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    run(&mut h, "agents.acp_log");
    let log = format!("{name} ACP log");
    wait(&mut h, "load in the log", |h| {
        h.buffer(&log).contains("session/load")
    });
    assert!(!h.buffer(&log).contains("fake-session-1"));
}

#[test]
fn restart_during_startup_recovers_the_queue_and_the_draft_behind_history_without_starting() {
    let Some(mut h) = harness(&["--scenario", "slow-init", "--delay-ms", "60000"]) else {
        return;
    };
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    wait(&mut h, "starting", |h| said(h, "Codex: starting"));
    h.type_text("queued").keys("C-c C-c");
    let queued = capture(&h);
    h.type_text("draft").keys("M-p");
    let doc = capture(&h);
    let entry = doc.buffers.iter().find(|b| b.kind == "agent").expect("thread");
    let name = entry.name.clone();
    let mut older = doc.clone();
    older
        .buffers
        .iter_mut()
        .find(|b| b.kind == "agent")
        .expect("thread")
        .data["draft"] = json!("old");
    assert_ne!(older.fingerprint(), doc.fingerprint());
    assert_eq!(entry.data["draft"], "draft");
    assert_eq!(entry.data["stopped"], true);
    assert!(entry.data.get("sessionId").is_none());
    drop(h);

    let mut h = harness(&[]).expect("the next editor");
    restore_doc(&mut h, &queued);
    restore_doc(&mut h, &queued);
    assert_eq!(
        capture(&h).buffers.iter().filter(|b| b.kind == "agent").count(),
        1
    );
    assert!(h.buffer(&name).ends_with("\nqueued"));
    drop(h);

    let mut h = harness(&[]).expect("the next editor");
    restore_doc(&mut h, &doc);
    assert!(acp(&h).is_none());
    assert!(h.buffer(&name).ends_with("\ndraft"));
    run(&mut h, "composer.previous");
    assert!(h.buffer(&name).ends_with("\nqueued"));
    run(&mut h, "composer.next");
    run(&mut h, "buffer.kill_current");
    wait(&mut h, "discard question", |h| {
        h.screen().contains("Discard the draft")
    });
    h.keys("n");
    run(&mut h, "window.quit");
    assert!(h.buffer(&name).ends_with("\ndraft"));
}

#[test]
fn restoring_over_a_live_thread_fills_an_empty_prompt_and_separates_a_conflict() {
    let Some(mut h) = harness(&["--scenario", "options"]) else {
        return;
    };
    let b = thread_of(&start(&mut h));
    let name = h.update(|cx| cx.editor().buffers.get(b).expect("thread").name().to_string());
    h.type_text("/script cancel-ok").keys("C-c C-c");
    wait(&mut h, "first prompt delivered", |h| {
        h.buffer(&name).contains("\n  working\n")
    });
    h.type_text("recorded").keys("C-c C-c");
    let doc = capture(&h);
    run(&mut h, "agents.cancel");
    wait_state(&mut h, AgentState::Done);
    h.keys("M-p C-c C-k");
    restore_doc(&mut h, &doc);
    assert!(thread_text(&mut h, b).ends_with("\nrecorded"));
    restore_doc(&mut h, &doc);
    assert_eq!(
        capture(&h).buffers.iter().filter(|b| b.kind == "agent").count(),
        1
    );
    h.advance(std::time::Duration::from_millis(500))
        .keys("C-c C-k")
        .type_text("live");
    restore_doc(&mut h, &doc);
    assert!(thread_text(&mut h, b).ends_with("\nlive"));
    run(&mut h, "agents.acp_retry");
    assert!(said(&h, "This conversation is running in another buffer"));
    restore_doc(&mut h, &doc);
    let after = capture(&h);
    assert_eq!(after.buffers.iter().filter(|b| b.kind == "agent").count(), 2);
    assert!(
        after
            .buffers
            .iter()
            .any(|b| b.data["draft"] == "recorded" && b.data["stopped"] == true)
    );
}
