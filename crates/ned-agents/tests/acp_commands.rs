// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The agent can replace its commands and settings while the user is choosing one.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread reads the fake's record"
)]

mod acp;

use std::path::PathBuf;

use acp::*;
use ned_agents::context::{self, Context};
use ned_agents::session::AgentState;
use ned_app::headless::Harness;
use ned_core::session::{record, restore};
use serde_json::json;

fn with_default_layout(scenario: &str) -> Option<(Harness, PathBuf)> {
    let mut h = harness(&[])?;
    let record = h.fixture().dir().join("record.jsonl");
    let args = ["--scenario", scenario, "--record", &record.to_string_lossy()];
    set_adapter(&mut h, &fake()?, &args);
    Some((h, record))
}

fn setup(scenario: &str) -> Option<(Harness, PathBuf)> {
    let (mut h, record) = with_default_layout(scenario)?;
    lua(&mut h, "ned.opt.prompt.layout = 'list'");
    Some((h, record))
}

fn popup(h: &Harness) -> String {
    let name = "completion-popup";
    if h.core()
        .read(|r| r.editor().buffers.by_name(name).is_some())
        .expect("a read")
    {
        h.buffer(name)
    } else {
        String::new()
    }
}

#[test]
fn editing_settings_and_rejecting_a_bad_entry_keep_the_configured_adapter() {
    let Some((mut h, record)) = with_default_layout("options") else {
        return;
    };
    lua(
        &mut h,
        r#"
        local a = ned.opt.agents.acp_adapters
        a.codex.env = { TEST_VALUE = "a,b" }
        a.codex.settings = { mode = "code" }
        ned.opt.agents.acp_adapters = a
        "#,
    );
    run(&mut h, "settings.change");
    h.type_text("agents.acp_adapters").keys("RET");
    h.type_text(r#", other = { command = "other", settings = { fast-mode = "on" } }"#)
        .keys("RET");
    assert!(said(&h, r#"["fast-mode"] = "on""#));
    lua(
        &mut h,
        r#"
        local a = ned.opt.agents.acp_adapters
        assert(a.codex.settings.mode == "code")
        a.gemini = { label = "Gemini" }
        local ok, err = pcall(ned.opt.set, { agents = { acp_adapters = a, choose = true } })
        assert(not ok and tostring(err):find("agents.acp_adapters.gemini.command", 1, true))
        assert(ned.opt.agents.acp_adapters.gemini == nil)
        assert(not ned.opt.agents.choose)
        "#,
    );
    let thread = thread_of(&start(&mut h));
    assert!(thread_text(&mut h, thread).contains("· Code"));
    assert_eq!(recorded(&record)[0]["env"]["TEST_VALUE"], "a,b");
    lua(
        &mut h,
        r#"ned.keys.set("global", "<f6>", "agents.change_setting")"#,
    );
    h.keys("<f6>").type_text("Fast mode");
    wait(&mut h, "the current assignment", |h| {
        h.screen().contains(r#"["fast-mode"] = "off""#)
    });
    lua(&mut h, r#"assert(ned.picker.session().layout == "inline")"#);
    h.keys("RET").type_text("On");
    wait(&mut h, "the new assignment", |h| {
        h.screen().contains(r#"["fast-mode"] = "on""#)
    });
    h.keys("C-g");
}

fn offer(h: &mut Harness, names: &str) {
    let id = acp(h).expect("a session").id;
    api_prompt(h, id, format!("/script commands {names}"));
    wait_state(h, AgentState::Done);
}

#[test]
fn a_selected_command_survives_a_repeat_and_a_reordered_list() {
    let Some((mut h, _)) = setup("ok") else {
        return;
    };
    let thread = thread_of(&start(&mut h));
    offer(&mut h, "read review");
    h.type_text("/r");
    wait(&mut h, "commands", |h| popup(h).contains("/review"));
    h.keys("<down>");
    offer(&mut h, "read review");
    offer(&mut h, "read run review");
    assert!(popup(&h).contains("/run"));
    offer(&mut h, "read run");
    assert!(popup(&h).contains("/review"));
    offer(&mut h, "read review");
    assert!(popup(&h).contains("/run"));
    h.keys("RET");
    assert!(thread_text(&mut h, thread).ends_with("/review"));
}

#[test]
fn return_follows_the_highlighted_command_even_without_navigation() {
    for scheme in ["emacs", "ned-adv360"] {
        let Some((mut h, _)) = setup("ok") else { return };
        use_scheme(&mut h, scheme);
        let thread = thread_of(&start(&mut h));
        offer(&mut h, "clean");
        h.type_text("/cl");
        wait(&mut h, "commands", |h| popup(h).contains("/clean"));
        offer(&mut h, "clone clean");
        assert!(popup(&h).contains("/clone"));
        offer(&mut h, "clone");
        assert!(popup(&h).contains("/clean"));
        h.keys("RET");
        assert!(thread_text(&mut h, thread).ends_with("\n/clean"));
    }
}

#[test]
fn returned_prefixes_ignore_repeated_return_and_late_suggestions() {
    for scheme in ["emacs", "ned-adv360"] {
        let Some((mut h, record)) = setup("ok") else {
            return;
        };
        use_scheme(&mut h, scheme);
        let thread = thread_of(&start(&mut h));
        offer(&mut h, "review");
        h.type_text("plain").keys("RET");
        wait_state(&mut h, AgentState::Done);
        h.type_text("/rev");
        wait(&mut h, "commands", |h| popup(h).contains("/review"));
        h.keys("C-g M-p RET");
        wait_state(&mut h, AgentState::Done);
        assert!(popup(&h).is_empty());
        h.keys("RET RET");
        assert!(thread_text(&mut h, thread).ends_with("\n/rev"));

        h.advance(std::time::Duration::from_millis(500)).keys("C-c C-k");
        h.type_text("$doc").keys("M-p RET");
        wait_state(&mut h, AgentState::Done);
        offer(&mut h, "review $docs:read");
        assert!(popup(&h).is_empty());
        h.keys("RET RET");
        assert!(thread_text(&mut h, thread).ends_with("\n$doc"));
        assert_eq!(
            recorded(&record)
                .iter()
                .filter(|m| m["method"] == "session/prompt")
                .count(),
            5
        );
        h.type_text("s");
        wait(&mut h, "skills after typing", |h| popup(h).contains("$docs:read"));
    }
}

#[test]
fn late_skills_follow_backspace_and_stay_closed_after_quit() {
    let Some((mut h, _)) = setup("ok") else {
        return;
    };
    let thread = thread_of(&start(&mut h));
    h.type_text("$docx").keys("<backspace>");
    assert!(thread_text(&mut h, thread).ends_with("$doc"));
    offer(&mut h, "$docs:read $docs:write");
    wait(&mut h, "skills", |h| popup(h).contains("$docs:write"));
    h.keys("C-g");
    offer(&mut h, "$docs:read $docs:search");
    assert!(popup(&h).is_empty());
    h.keys("C-c C-k").type_text("/re").keys("C-g");
    offer(&mut h, "read review");
    assert!(popup(&h).is_empty(), "quit before the first slash list");
}

#[test]
fn commands_and_skills_complete_as_text_only_at_the_start_of_the_prompt() {
    let Some((mut h, record)) = setup("commands") else {
        return;
    };
    let thread = thread_of(&start(&mut h));
    h.type_text("/");
    wait(&mut h, "command descriptions", |h| {
        popup(h).contains("The plan command")
    });
    assert!(popup(&h).contains("/clear") && popup(&h).contains("/new"));
    assert!(!popup(&h).contains("$docs"));
    h.type_text("rev").keys("RET");
    assert!(thread_text(&mut h, thread).ends_with("/review"));
    h.type_text(" src/").keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);

    h.type_text("$docs:");
    wait(&mut h, "the skill", |h| popup(h).contains("$docs:write-page"));
    assert!(!popup(&h).contains("/plan"));
    h.keys("TAB C-c C-c");
    wait_state(&mut h, AgentState::Done);
    let sent: Vec<_> = recorded(&record)
        .into_iter()
        .filter(|m| m["method"] == "session/prompt")
        .map(|m| m["params"]["prompt"][0]["text"].clone())
        .collect();
    assert_eq!(sent, [json!("/review src/"), json!("$docs:write-page")]);

    h.type_text("/script commands").keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    h.type_text("ask /");
    assert!(popup(&h).is_empty());
    h.keys("C-c C-k").type_text("/");
    wait(&mut h, "the replacement command list", |h| {
        popup(h).contains("/test")
    });
    assert_eq!(popup(&h).matches("/new").count(), 1);
    h.type_text("new").keys("C-c C-c");
    wait(&mut h, "the agent's own command", |_| {
        recorded(&record)
            .iter()
            .any(|m| m["params"]["prompt"][0]["text"] == "/new")
    });
}

#[test]
fn editing_the_command_reopens_completion_and_acceptance_replaces_the_whole_word() {
    let Some((mut h, _)) = setup("commands") else {
        return;
    };
    let thread = thread_of(&start(&mut h));
    h.type_text("/re");
    wait(&mut h, "review", |h| popup(h).contains("/review"));
    h.type_text("z");
    wait(&mut h, "no match", |h| popup(h).is_empty());
    h.keys("DEL");
    wait(&mut h, "review after deletion", |h| popup(h).contains("/review"));
    h.keys("C-g C-b C-f");
    assert!(popup(&h).is_empty());
    h.type_text("v");
    wait(&mut h, "review after typing", |h| popup(h).contains("/review"));
    h.type_text("zz x").keys("C-b C-b C-b C-b");
    assert!(popup(&h).is_empty());
    h.keys("C-d");
    wait(&mut h, "review in the middle", |h| popup(h).contains("/review"));
    h.keys("TAB");
    assert!(thread_text(&mut h, thread).ends_with("/review x"));
    assert!(popup(&h).is_empty());
    h.keys("C-c C-k").type_text("$docz");
    assert!(popup(&h).is_empty());
    h.keys("DEL");
    wait(&mut h, "the skill after deletion", |h| {
        popup(h).contains("$docs:write-page")
    });
}

fn choose(h: &mut Harness, setting: &str, current: &str, value: &str) {
    run(h, "agents.change_setting");
    wait(h, "the settings", |h| h.screen().contains("Change setting"));
    h.type_text(setting).keys("RET");
    let title = format!("{setting} ({current})");
    wait(h, "the values", |h| h.screen().contains(&title));
    h.type_text(value).keys("RET");
}

#[test]
fn clear_keeps_the_conversation_settings_and_the_buffer() {
    let Some((mut h, record)) = setup("options") else {
        return;
    };
    let first = start(&mut h);
    let name = h.update(|cx| first.name(cx.editor()));
    choose(&mut h, "Model", "Fast", "Slow");
    wait(&mut h, "Slow", |h| h.buffer(&name).contains("Slow · Low"));
    choose(&mut h, "Reasoning effort", "Low", "High");
    wait(&mut h, "High", |h| h.buffer(&name).contains("Slow · High"));
    h.keys("S-TAB");
    wait(&mut h, "Code", |h| h.buffer(&name).contains("Slow · High · Code"));
    h.type_text("old prompt").keys("RET");
    wait_state(&mut h, AgentState::Done);
    let next = record.with_file_name("fresh.jsonl");
    set_adapter(
        &mut h,
        &fake().expect("the fake"),
        &["--scenario", "options", "--record", &next.to_string_lossy()],
    );
    h.type_text("/cl");
    wait(&mut h, "ned's command", |h| popup(h).contains("/clear"));
    h.keys("RET");
    assert!(h.buffer(&name).ends_with("\nSlow · High · Code\n/clear"));
    h.keys("RET");
    let fresh = wait_state(&mut h, AgentState::Idle);
    assert_ne!(fresh.id, first.id);
    assert_eq!(thread_of(&fresh), thread_of(&first));
    let messages = recorded(&next);
    assert_eq!(messages[0]["cwd"], recorded(&record)[0]["cwd"]);
    assert!(messages.iter().any(|m| m["method"] == "session/new"));
    assert!(!h.buffer(&name).contains("old prompt"));
    assert!(h.buffer(&name).contains("Slow · High · Code"));
}

#[test]
fn a_new_conversation_remembers_model_and_effort_but_never_mode() {
    let Some((mut h, _)) = setup("options") else {
        return;
    };
    let first = start(&mut h);
    let name = h.update(|cx| first.name(cx.editor()));
    choose(&mut h, "Model", "Fast", "Slow");
    wait(&mut h, "Slow", |h| h.buffer(&name).contains("Slow · Low"));
    choose(&mut h, "Reasoning effort", "Low", "High");
    wait(&mut h, "High", |h| h.buffer(&name).contains("Slow · High"));
    choose(&mut h, "Mode", "Ask", "Code");
    wait(&mut h, "Code", |h| h.buffer(&name).contains("Slow · High · Code"));
    run(&mut h, "agents.new_here");
    wait(&mut h, "a new thread in Ask mode", |h| {
        h.screen().contains("Slow · High · Ask")
    });
    assert!(h.buffer(&name).contains("Slow · High · Code"));

    lua(
        &mut h,
        "local adapters = ned.opt.agents.acp_adapters
         adapters.codex.settings = { model = 'fast' }
         ned.opt.agents.acp_adapters = adapters",
    );
    run(&mut h, "agents.new_here");
    wait(&mut h, "Fast with no effort", |h| {
        h.screen().contains("Fast · Ask")
    });
    assert!(!h.screen().contains("does not offer"));
}

#[test]
fn claude_settings_follow_the_agents_replacement_list_and_leave_the_prompt_alone() {
    let Some((mut h, record)) = setup("claude-options") else {
        return;
    };
    let session = start(&mut h);
    let name = h.update(|cx| session.name(cx.editor()));
    assert!(h.buffer(&name).contains("Xhigh · Auto"));
    choose(&mut h, "Ultracode", "Off", "On");
    wait(&mut h, "Ultracode", |h| {
        h.buffer(&name).contains("Xhigh · Ultracode · Auto")
    });
    choose(&mut h, "Fast mode", "Off", "On");
    wait(&mut h, "Fast mode", |h| {
        h.buffer(&name).contains("Ultracode · Fast mode · Auto")
    });
    choose(&mut h, "Effort", "Xhigh", "Low");
    wait(&mut h, "Ultracode turned off by the agent", |h| {
        h.buffer(&name).contains("Low · Fast mode · Auto")
    });
    choose(&mut h, "Agent", "Default", "other");
    h.type_text("use ultracode").keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    let messages = recorded(&record);
    assert!(
        messages
            .iter()
            .any(|m| m["params"]["configId"] == "agent" && m["params"]["value"] == "other")
    );
    assert!(
        messages
            .iter()
            .any(|m| m["params"]["prompt"][0]["text"] == "use ultracode")
    );
}

#[test]
fn ultracode_from_init_returns_only_with_its_conversation() {
    let Some((mut h, _)) = setup("claude-options") else {
        return;
    };
    lua(
        &mut h,
        "local adapters = ned.opt.agents.acp_adapters
         adapters.codex.settings = { ultracode = 'on' }
         ned.opt.agents.acp_adapters = adapters",
    );
    let first = thread_of(&start(&mut h));
    assert!(thread_text(&mut h, first).contains("Xhigh · Ultracode · Auto"));
    h.update(|cx| cx.editor().kill_buffer(first));
    wait(&mut h, "closed", |h| acp(h).is_none());
    set_adapter(&mut h, &fake().expect("fake"), &["--scenario", "claude-options"]);
    run(&mut h, "agents.new_here");
    let new = thread_of(&wait_state(&mut h, AgentState::Idle));
    assert!(thread_text(&mut h, new).contains("Xhigh · Auto"));
    h.update(|cx| cx.editor().kill_buffer(new));
    wait(&mut h, "closed", |h| acp(h).is_none());

    run(&mut h, "agents.resume");
    wait(&mut h, "the saved session", |h| {
        h.screen().contains("Fix the login")
    });
    h.type_text("login").keys("RET");
    wait(&mut h, "opening the session", |h| {
        acp(h).is_some() || h.screen().contains("Let Codex and other ACP agents")
    });
    if acp(&h).is_none() {
        h.advance(std::time::Duration::from_millis(500)).keys("M-y");
    }
    let loaded = thread_of(&wait_state(&mut h, AgentState::Idle));
    assert!(thread_text(&mut h, loaded).contains("Xhigh · Ultracode · Auto"));
}

#[test]
fn explicitly_choosing_current_values_replaces_earlier_settings() {
    let Some((mut h, record)) = setup("options") else {
        return;
    };
    let session = start(&mut h);
    let name = h.update(|cx| session.name(cx.editor()));
    choose(&mut h, "Mode", "Ask", "Ask");
    h.update(|cx| ned_agents::hub::kill(cx, session.id))
        .expect("kill");
    wait(&mut h, "stopped", |h| acp(h).is_none());
    run(&mut h, "agents.acp_retry");
    h.type_text("first").keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    let calls = recorded(&record);
    let prompt = calls
        .iter()
        .position(|m| m["method"] == "session/prompt")
        .expect("prompt");
    assert_eq!(calls[prompt - 1]["method"], "session/set_config_option");
    assert_eq!(calls[prompt - 1]["params"]["value"], "ask");
    for (setting, old, new, status) in [
        ("Model", "Fast", "Slow", "Slow · Low · Ask"),
        ("Reasoning effort", "Low", "High", "Slow · High · Ask"),
        ("Model", "Slow", "Fast", "Fast · Ask"),
        ("Model", "Fast", "Slow", "Slow · Low · Ask"),
        ("Reasoning effort", "Low", "Low", "Slow · Low · Ask"),
    ] {
        choose(&mut h, setting, old, new);
        wait(&mut h, status, |h| h.buffer(&name).contains(status));
    }
    let doc = h
        .core()
        .read(|r| record::capture(r.editor()).doc)
        .expect("capture");
    let saved = doc.buffers.iter().find(|b| b.kind == "agent").expect("agent");
    assert_eq!(
        saved.data["settings"],
        json!({"model":"slow", "mode":"ask", "reasoning_effort":"low"})
    );
}

#[test]
fn a_bad_or_contradictory_mode_answer_keeps_sending_blocked() {
    for scenario in ["bad-mode", "conflicting-mode"] {
        let Some((mut h, record)) = setup(scenario) else {
            return;
        };
        let session = start(&mut h);
        let name = h.update(|cx| session.name(cx.editor()));
        choose(&mut h, "Mode", "Ask", "Code");
        h.type_text("hold this").keys("C-c C-c");
        wait(&mut h, "unconfirmed mode", |h| {
            h.buffer(&name).contains("Could not set mode code")
        });
        assert!(!recorded(&record).iter().any(|m| m["method"] == "session/prompt"));
    }
}

#[test]
fn choosing_a_model_replaces_the_list_and_next_mode_uses_the_config_option() {
    let Some((mut h, record)) = setup("options") else {
        return;
    };
    let session = start(&mut h);
    let thread = h.update(|cx| session.name(cx.editor()));
    h.type_text("keep this draft");
    choose(&mut h, "Model", "Fast", "Slow");
    wait(&mut h, "the new effort", |h| {
        h.buffer(&thread).contains("Slow · Low · Ask")
    });
    choose(&mut h, "Reasoning effort", "Low", "High");
    wait(&mut h, "the chosen effort", |h| {
        h.buffer(&thread).contains("Slow · High · Ask")
    });
    run(&mut h, "agents.next_mode");
    wait(&mut h, "the next mode", |h| {
        h.buffer(&thread).contains("Slow · High · Code")
    });
    assert!(h.buffer(&thread).ends_with("keep this draft"));
    let sent: Vec<_> = recorded(&record)
        .into_iter()
        .filter(|m| m["method"] == "session/set_config_option")
        .map(|m| m["params"].clone())
        .collect();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[2]["configId"], "mode");
    assert_eq!(sent[2]["value"], "code");

    h.keys("C-c C-k").type_text("/script options").keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    assert!(
        h.buffer(&thread).ends_with("\nSlow · Ask\n"),
        "the model remains and the separate mode list supplies Ask"
    );
}

#[test]
fn next_mode_skips_modes_without_questions_but_the_picker_still_offers_them() {
    let Some((mut h, record)) = setup("options") else {
        return;
    };
    let session = start(&mut h);
    let thread = h.update(|cx| session.name(cx.editor()));
    choose(&mut h, "Mode", "Ask", "Code");
    wait(&mut h, "Code mode", |h| h.buffer(&thread).contains("· Code"));
    run(&mut h, "agents.next_mode");
    wait(&mut h, "Ask mode", |h| h.buffer(&thread).contains("· Ask"));
    choose(&mut h, "Mode", "Ask", "Full access");
    wait(&mut h, "Full access", |h| {
        h.buffer(&thread).contains("· Full access")
    });
    let modes: Vec<_> = recorded(&record)
        .into_iter()
        .filter(|m| m["params"]["configId"] == "mode")
        .map(|m| m["params"]["value"].clone())
        .collect();
    assert_eq!(modes, [json!("code"), json!("ask"), json!("agent-full-access")]);
}

#[test]
fn a_modes_only_agent_uses_the_same_picker_and_cycles_back_to_the_first_mode() {
    let Some((mut h, record)) = setup("modes-only") else {
        return;
    };
    let session = start(&mut h);
    let thread = h.update(|cx| session.name(cx.editor()));
    choose(&mut h, "Mode", "Ask", "Code");
    wait(&mut h, "Code mode", |h| h.buffer(&thread).contains("\nCode\n"));
    run(&mut h, "agents.next_mode");
    wait(&mut h, "Ask mode", |h| h.buffer(&thread).contains("\nAsk\n"));
    let modes: Vec<_> = recorded(&record)
        .into_iter()
        .filter(|m| m["method"] == "session/set_mode")
        .map(|m| m["params"]["modeId"].clone())
        .collect();
    assert_eq!(modes, [json!("code"), json!("ask")]);
}

#[test]
fn a_model_setting_can_coexist_with_legacy_modes_and_unknown_modes_need_a_choice() {
    let Some(mut h) = harness(&[]) else { return };
    let record = h.fixture().dir().join("record.jsonl");
    lua(
        &mut h,
        &format!(
            "ned.opt.prompt.layout = 'list'
         ned.opt.agents.default = 'helper'
         ned.opt.agents.use_acp = {{ 'helper' }}
         ned.opt.agents.acp_adapters = {{ helper = {{
           label = 'Helper', command = {}, args = {{ '--scenario', 'mixed', '--record', {} }}
         }} }}",
            quoted(&fake().expect("the fake").to_string_lossy()),
            quoted(&record.to_string_lossy())
        ),
    );
    run(&mut h, "agents.new_here");
    wait(&mut h, "trust", |h| h.screen().contains("Let Helper"));
    h.advance(std::time::Duration::from_millis(500)).keys("M-y");
    let session = wait_state(&mut h, AgentState::Idle);
    let thread = h.update(|cx| session.name(cx.editor()));
    assert!(h.buffer(&thread).contains("Fast · Ask"));
    run(&mut h, "agents.next_mode");
    wait(&mut h, "choose explicitly", |h| h.screen().contains("Mode (Ask)"));
    h.type_text("Plan").keys("RET");
    wait(&mut h, "plan", |h| h.buffer(&thread).contains("Fast · Plan"));
    let modes: Vec<_> = recorded(&record)
        .into_iter()
        .filter(|m| m["method"] == "session/set_mode")
        .map(|m| m["params"]["modeId"].clone())
        .collect();
    assert_eq!(modes, [json!("plan")]);
}

#[test]
fn a_restored_conversation_applies_user_choices_before_sending_and_stops_on_a_refused_mode() {
    let Some((mut h, _)) = setup("options") else {
        return;
    };
    let work = ned_platform::test_tools::Scratch::with_prefix("acp-settings").expect("folder");
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("scratch").expect("scratch");
        ed.buffers.get_mut(b).expect("scratch").dir = work.to_path_buf();
    });
    lua(
        &mut h,
        "local adapters = ned.opt.agents.acp_adapters
         adapters.codex.settings = { mode = 'code' }
         ned.opt.agents.acp_adapters = adapters",
    );
    let session = start(&mut h);
    let thread = h.update(|cx| session.name(cx.editor()));
    choose(&mut h, "Model", "Fast", "Slow");
    wait(&mut h, "Slow model", |h| {
        h.buffer(&thread).contains("Slow · Low · Code")
    });
    choose(&mut h, "Reasoning effort", "Low", "High");
    wait(&mut h, "High effort", |h| {
        h.buffer(&thread).contains("Slow · High · Code")
    });
    run(&mut h, "agents.next_mode");
    wait(&mut h, "Ask mode", |h| {
        h.buffer(&thread).contains("Slow · High · Ask")
    });
    lua(
        &mut h,
        "ned.tab.new { name = 'notes', buffer = ned.buffer.get('scratch') }",
    );
    let doc = h
        .core()
        .read(|r| record::capture(r.editor()).doc)
        .expect("capture");
    drop(h);

    for scenario in ["options", "refuse-mode"] {
        let (mut h, record) = setup(scenario).expect("the next editor");
        let doc = doc.clone();
        h.run("restore", move |core| async move {
            restore::restore(&core, &doc).await.expect("restored");
        })
        .expect("hidden tab");
        lua(&mut h, "ned.tab.select(1)");
        answer_trust(&mut h, "y");
        wait(&mut h, "the thread", |h| acp(h).is_some());
        h.type_text("first").keys("C-c C-c");
        let refused = scenario == "refuse-mode";
        let state = if refused {
            AgentState::Idle
        } else {
            AgentState::Done
        };
        let session = wait_state(&mut h, state);
        let text = thread_text(&mut h, thread_of(&session));
        let sent = recorded(&record);
        let methods: Vec<_> = sent.iter().filter_map(|m| m["method"].as_str()).collect();
        assert_eq!(&methods[..2], ["initialize", "session/load"]);
        let choices: Vec<_> = sent
            .iter()
            .filter(|m| m["method"] == "session/set_config_option")
            .map(|m| (&m["params"]["configId"], &m["params"]["value"]))
            .collect();
        assert_eq!(
            json!(choices),
            json!([["model", "slow"], ["reasoning_effort", "high"], ["mode", "ask"]])
        );
        if refused {
            assert!(text.contains("Could not restore mode ask"), "{text}");
            assert!(text.ends_with("\nfirst"), "{text}");
            assert!(!methods.contains(&"session/prompt"));
            let name = h.update(|cx| session.name(cx.editor()));
            choose(&mut h, "Mode", "Code", "Code");
            wait(&mut h, "mode confirmed", |h| {
                !h.buffer(&name).contains("Could not restore mode")
            });
            h.keys("C-c C-k").type_text("confirmed").keys("C-c C-c");
            wait_state(&mut h, AgentState::Done);
            let sent = recorded(&record);
            let mut prompts = sent.iter().filter(|m| m["method"] == "session/prompt");
            assert_eq!(
                prompts.next().expect("confirmed prompt")["params"]["prompt"][0]["text"],
                "confirmed"
            );
            assert!(prompts.next().is_none());
        } else {
            assert!(text.contains("Slow · High · Ask"), "{text}");
            assert_eq!(methods.last(), Some(&"session/prompt"));
        }
    }
}

#[test]
fn a_missing_saved_mode_can_be_forgotten_before_sending() {
    let Some((mut h, _)) = setup("options") else {
        return;
    };
    let session = start(&mut h);
    let name = h.update(|cx| session.name(cx.editor()));
    run(&mut h, "agents.next_mode");
    wait(&mut h, "Code mode", |h| h.buffer(&name).contains("· Code"));
    h.type_text("/script exit-mid-prompt").keys("C-c C-c");
    wait(&mut h, "disconnected", |h| h.buffer(&name).contains("Reconnect"));
    let record = h.fixture().dir().join("retry.jsonl");
    let args = ["--scenario", "slow-load", "--record", &record.to_string_lossy()];
    set_adapter(&mut h, &fake().expect("the fake"), &args);
    run(&mut h, "agents.acp_retry");
    wait(&mut h, "reconnecting", |h| {
        acp(h).is_some_and(|s| s.id != session.id)
    });
    let id = acp(&h).expect("reconnecting").id;
    let files = Context::Files(vec![(h.path("notes.txt"), "notes.txt".into())]);
    h.update(|cx| context::deliver(cx, id, &files)).expect("attached");
    h.type_text("continue").keys("C-c C-c");
    assert!(
        h.buffer(&name)
            .contains("Queued: continue (attached: @notes.txt)")
    );
    h.type_text("later");
    wait(&mut h, "missing mode", |h| {
        h.buffer(&name).contains("Could not restore mode code")
    });
    assert!(h.buffer(&name).ends_with("\nlater"));
    assert!(!h.buffer(&name).contains("Attached:"));
    run(&mut h, "composer.previous");
    assert!(h.buffer(&name).contains("Attached: @notes.txt"));
    run(&mut h, "composer.next");
    assert!(h.buffer(&name).ends_with("\nlater"));
    assert!(!h.buffer(&name).contains("Attached:"));
    run(&mut h, "composer.previous");
    h.keys("C-c C-c");
    assert!(h.buffer(&name).ends_with("continue"));
    run(&mut h, "agents.change_setting");
    wait(&mut h, "the settings", |h| h.screen().contains("Change setting"));
    h.type_text("Reset mode").keys("RET");
    wait(&mut h, "confirm default", |h| {
        h.screen().contains("Forget the saved mode")
    });
    h.advance(std::time::Duration::from_millis(500)).keys("M-y");
    assert!(!h.buffer(&name).contains("Could not restore mode"));
    assert!(!recorded(&record).iter().any(|m| m["method"] == "session/prompt"));
    h.keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    assert!(h.buffer(&name).contains("You said: continue"));
    assert!(h.buffer(&name).ends_with("\nlater"));
    let sent = recorded(&record);
    let prompt = sent
        .iter()
        .find(|m| m["method"] == "session/prompt")
        .expect("sent");
    assert_eq!(prompt["params"]["prompt"][0]["type"], "resource_link");
    assert_eq!(prompt["params"]["prompt"][1]["text"], "continue");
}

#[test]
fn closing_a_thread_keeps_a_later_mode_report_or_refusal_ahead_of_the_old_choice() {
    fn reopen(h: &mut Harness) {
        run(h, "agents.resume");
        wait(h, "saved session", |h| h.screen().contains("Fix the login"));
        h.type_text("login").keys("RET");
        wait(h, "reopening", |h| {
            acp(h).is_some() || h.screen().contains("Let Codex and other ACP agents")
        });
        if acp(h).is_none() {
            answer_trust(h, "y");
            wait(h, "session", |h| acp(h).is_some());
        }
    }

    for (scenario, update, on_reopen) in [
        ("options", Some("mode-ask"), "slow-load"),
        ("options", Some("options-ask"), "options"),
        ("refuse-mode", None, "slow-load"),
    ] {
        let Some((mut h, record)) = setup(scenario) else {
            return;
        };
        lua(&mut h, "ned.opt.agents.use_acp = { 'codex' }");
        reopen(&mut h);
        let first = wait_state(&mut h, AgentState::Idle);
        let name = h.update(|cx| first.name(cx.editor()));
        if let Some(script) = update {
            choose(&mut h, "Mode", "Code", "Full access");
            wait(&mut h, "Full access", |h| {
                h.buffer(&name).contains("· Full access")
            });
            h.type_text(&format!("/script {script}")).keys("C-c C-c");
            wait_state(&mut h, AgentState::Done);
            assert!(h.buffer(&name).contains("· Ask"));
        } else {
            choose(&mut h, "Mode", "Code", "Code");
            choose(&mut h, "Mode", "Code", "Ask");
            wait(&mut h, "refusal", |h| {
                h.buffer(&name).contains("Could not set mode ask")
            });
        }
        h.update(|cx| cx.editor().kill_buffer(thread_of(&first)));
        wait(&mut h, "closed", |h| acp(h).is_none());
        set_adapter(
            &mut h,
            &fake().expect("adapter"),
            &["--scenario", on_reopen, "--record", &record.to_string_lossy()],
        );
        reopen(&mut h);
        let resumed = acp(&h).expect("reopening");
        let name = h.update(|cx| resumed.name(cx.editor()));
        if on_reopen == "slow-load" {
            let files = Context::Files(vec![(h.path("notes.txt"), "notes.txt".into())]);
            h.update(|cx| context::deliver(cx, resumed.id, &files))
                .expect("attached");
        }
        h.type_text("continue").keys("C-c C-c");
        if on_reopen == "slow-load" {
            assert!(
                h.buffer(&name)
                    .contains("Queued: continue (attached: @notes.txt)")
            );
        }
        wait(&mut h, "mode required", |h| {
            h.buffer(&name).contains("Could not restore mode ask")
        });
        assert!(h.buffer(&name).ends_with("continue"));
        if on_reopen == "slow-load" {
            // The queued send was the last command. Stop can arrive just as the mode is refused.
            h.keys("C-c C-k");
            assert!(h.buffer(&name).ends_with("\ncontinue"));
            assert!(h.buffer(&name).contains("Attached: @notes.txt"));
        }
        let sent = recorded(&record);
        assert!(sent.iter().any(|m| m["method"] == "session/load"));
        assert!(
            !sent
                .iter()
                .any(|m| m["method"] == "session/prompt" || m["params"]["configId"] == "mode")
        );
    }
}

#[test]
fn retry_applies_startup_settings_and_the_last_reported_mode_before_the_prompt() {
    let ask: &[&str] = &["slow", "high", "ask", "prompt"];
    let full: &[&str] = &["slow", "high", "agent-full-access", "prompt"];
    // The replacement list resets the model to Fast and drops its effort setting.
    let reset: &[&str] = &["ask", "prompt"];
    for (initial, update, expected) in [
        ("ask", None, ask),
        ("agent-full-access", None, full),
        ("agent-full-access", Some("mode-ask"), ask),
        ("agent-full-access", Some("options-ask"), reset),
    ] {
        let Some((mut h, record)) = setup("options") else {
            return;
        };
        lua(
            &mut h,
            &format!(
                "local adapters = ned.opt.agents.acp_adapters
                 adapters.codex.settings = {{ model = 'slow', reasoning_effort = 'high', mode = '{initial}' }}
                 ned.opt.agents.acp_adapters = adapters"
            ),
        );
        let session = start(&mut h);
        let name = h.update(|cx| session.name(cx.editor()));
        assert!(h.buffer(&name).contains("Slow · High · "));
        if let Some(script) = update {
            h.type_text(&format!("/script {script}")).keys("C-c C-c");
            wait_state(&mut h, AgentState::Done);
        }
        h.type_text("/script exit-mid-prompt").keys("C-c C-c");
        wait(&mut h, "connection lost", |h| {
            h.buffer(&name).contains("Reconnect")
        });
        assert!(!said(&h, "fake: crashing"), "{}", h.buffer("Messages"));
        run(&mut h, "agents.acp_retry");
        wait_state(&mut h, AgentState::Idle);
        h.type_text("again").keys("C-c C-c");
        wait_state(&mut h, AgentState::Done);
        let sent = recorded(&record);
        let values: Vec<_> = sent
            .iter()
            .filter_map(|m| match m["method"].as_str()? {
                "session/set_config_option" => m["params"]["value"].as_str(),
                "session/prompt" => Some("prompt"),
                _ => None,
            })
            .collect();
        assert_eq!(values, expected, "{initial} {update:?}");
    }
}

#[test]
fn a_stopped_conversation_passes_on_its_confirmed_mode_after_a_refusal() {
    let Some((mut h, _)) = setup("options") else {
        return;
    };
    let first = start(&mut h);
    let name = h.update(|cx| first.name(cx.editor()));
    let adapter = fake().expect("adapter");
    let stop = |h: &mut Harness, id| {
        h.update(|cx| ned_agents::hub::kill(cx, id)).expect("stop");
        wait(h, "stopped", |h| acp(h).is_none());
    };
    stop(&mut h, first.id);
    set_adapter(&mut h, &adapter, &["--scenario", "refuse-mode"]);
    run(&mut h, "agents.acp_retry");
    let resumed = wait_state(&mut h, AgentState::Idle);
    choose(&mut h, "Mode", "Code", "Code");
    choose(&mut h, "Mode", "Code", "Ask");
    wait(&mut h, "refusal", |h| {
        h.buffer(&name).contains("Could not set mode ask")
    });
    stop(&mut h, resumed.id);
    set_adapter(&mut h, &adapter, &["--scenario", "options"]);
    run(&mut h, "agents.new_conversation");
    wait_state(&mut h, AgentState::Idle);
    assert!(h.buffer(&name).contains("Fast · Code"), "{}", h.buffer(&name));
}

#[test]
fn startup_settings_follow_the_new_models_choices_and_a_missing_mode_stops_the_prompt() {
    let Some((mut h, record)) = setup("options") else {
        return;
    };
    lua(
        &mut h,
        r#"
        local adapters = ned.opt.agents.acp_adapters
        adapters.codex.settings = { model = "slow", reasoning_effort = "high", mode = "missing" }
        ned.opt.agents.acp_adapters = adapters
    "#,
    );
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    wait(&mut h, "a session", |h| acp(h).is_some());
    h.type_text("first").keys("C-c C-c");
    let session = wait_state(&mut h, AgentState::Idle);
    let text = thread_text(&mut h, thread_of(&session));
    assert!(text.contains("Slow · High · Ask"), "{text}");
    assert!(
        text.contains(&format!(
            "Could not set mode missing. Use {} to choose or reset the mode.",
            h.update(
                |cx| ned_core::keymap::describe::KeyNames::here(cx.editor()).key("agents.change_setting")
            )
        )),
        "{text}"
    );
    let messages = recorded(&record);
    let methods: Vec<_> = messages
        .iter()
        .filter_map(|m| match m["method"].as_str()? {
            "session/set_config_option" => m["params"]["configId"].as_str(),
            "session/prompt" => Some("prompt"),
            _ => None,
        })
        .collect();
    assert_eq!(methods, ["model", "reasoning_effort"]);
    let doc = capture(&h);
    let saved = doc.buffers.iter().find(|b| b.kind == "agent").expect("agent");
    assert_eq!(
        saved.data["refusedMode"],
        json!({"key": "mode", "value": "missing"})
    );
    assert!(saved.data["settings"].get("mode").is_none());
}
