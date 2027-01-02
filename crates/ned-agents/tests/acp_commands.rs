// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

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

/// The private PATH records the actual argument boundaries before handing ACP to the fake.
#[test]
fn each_bundled_adapter_starts_with_its_flags_from_the_picker() {
    if !ned_platform::test_tools::unix_only("The adapter wrappers run directly via #!/bin/sh.") {
        return;
    }
    let Some(mut h) = harness(&[]) else { return };
    let env = &h.core().services().env;
    env.set_user_var("PATH", Some(h.fixture().dir().as_os_str().to_owned()));
    env.set_exec_path(Vec::new(), Vec::new());
    env.set_user_var("NED_TEST_ACP", Some(fake().expect("adapter").into_os_string()));
    lua(
        &mut h,
        "ned.opt.agents.acp_adapters = {}
         ned.opt.append('agents.use_acp', 'claude')
         ned.opt.agents.choose = true
         ned.opt.prompt.layout = 'list'",
    );
    let shim = r#"#!/bin/sh
printf '%s\n' "${0##*/}" "$@" > "$0.args"
if [ "${0##*/}" = droid ]; then
    [ "$DROID_DISABLE_AUTO_UPDATE" = true ] && [ "$FACTORY_DROID_AUTO_UPDATE_ENABLED" = false ] || exit 2
fi
exec "$NED_TEST_ACP"
"#;
    for (kind, line) in [
        ("codex", "codex-acp"),
        ("agy", "antigravity acp --process-per-session"),
        ("amp", "amp-acp"),
        ("claude", "claude-agent-acp --hide-claude-auth"),
        ("cline", "cline --acp"),
        ("copilot", "copilot --acp"),
        ("cursor", "cursor-agent acp"),
        ("devin", "devin acp"),
        ("droid", "droid exec --output-format acp-daemon"),
        ("gemini", "gemini --acp"),
        ("grok", "grok agent stdio"),
        ("kilo", "kilo acp"),
        ("kimi", "kimi acp"),
        ("kiro", "kiro-cli acp"),
        ("muse", "muse acp"),
        ("opencode", "opencode acp"),
        ("pi", "pi-acp"),
        ("qodercli", "qodercli --acp"),
        ("qwen", "qwen --acp"),
    ] {
        let expected: Vec<_> = line.split_whitespace().collect();
        let program = expected[0];
        h.fixture().write(program, shim).expect("wrapper");
        ned_platform::test_tools::set_mode(&h.path(program), 0o700).expect("executable");
        lua(&mut h, &format!("ned.opt.agents.default = '{kind}'"));
        run(&mut h, "agents.new_here");
        wait(&mut h, kind, |h| h.screen().contains("Agent ("));
        assert_eq!(
            lua(&mut h, "return ned.picker.session().current").as_str(),
            Some(kind)
        );
        h.keys("RET");
        if kind == "codex" {
            answer_trust(&mut h, "y");
        }
        let session = wait_state(&mut h, AgentState::Idle);
        assert_eq!(&*session.kind, kind);
        let args = h
            .fixture()
            .read(&format!("{program}.args"))
            .expect("recorded arguments");
        assert_eq!(args.lines().collect::<Vec<_>>(), expected, "{kind}");
        h.update(|cx| ned_agents::hub::kill(cx, session.id))
            .expect("stop");
        wait(&mut h, "closed adapter", |h| {
            acp(h).is_none() && jobs_of(h, &session).is_empty()
        });
    }
}

#[test]
fn a_prefixed_project_start_can_choose_acp_over_a_terminal_command_in_each_placement() {
    for (placement, attach) in [("window", true), ("popup", false), ("tab", true)] {
        let Some((mut h, record)) = setup("ok") else {
            return;
        };
        h.fixture().write("proj/.project", "").expect("project marker");
        h.fixture().write("proj/src/a.txt", "one\ntwo\n").expect("file");
        open_file(&mut h, "proj/src/a.txt");
        lua(
            &mut h,
            &format!(
                "ned.opt.agents.placement = '{placement}'
                 ned.opt.agents.new_sends_region = {attach}
                 ned.opt.agents.program = 'no-such-terminal'
                 ned.opt.agents.executables = {{ codex = {} }}
                 ned.keys.set('global', '<f6>', 'agents.new_project')",
                quoted(&fake().expect("program").to_string_lossy())
            ),
        );
        select_region(&mut h, 0, 4);
        h.keys("C-u <f6>");
        wait(&mut h, "agent picker", |h| {
            h.screen().contains("codex in a terminal")
        });
        h.keys("RET");
        answer_trust(&mut h, "y");
        let thread = thread_of(&wait_state(&mut h, AgentState::Idle));
        let requests = recorded(&record);
        let new = requests
            .iter()
            .find(|m| m["method"] == "session/new")
            .expect("new");
        assert_eq!(new["params"]["cwd"], json!(h.path("proj")));
        assert_eq!(thread_text(&mut h, thread).contains("Attached:"), attach);
        h.update(|cx| {
            let ed = cx.editor();
            let frame = &ed.frames[ed.focused_frame().expect("frame")];
            let tab = frame.tab().expect("selected tab");
            assert_eq!(ed.views[tab.selected].buffer, thread);
            assert_eq!(frame.tabs.len(), if placement == "tab" { 2 } else { 1 });
            assert_eq!(
                tab.side.as_ref().map(|s| s.view) == Some(tab.selected),
                placement == "popup"
            );
        });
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
fn the_local_model_command_opens_the_agents_choices_and_keeps_attachments() {
    let Some((mut h, record)) = setup("options") else {
        return;
    };
    let session = start(&mut h);
    let name = h.update(|cx| session.name(cx.editor()));
    let files = Context::Files(vec![(h.path("notes.txt"), "notes.txt".into())]);
    h.update(|cx| context::deliver(cx, session.id, &files))
        .expect("attached");
    h.type_text("/mo");
    wait(&mut h, "the model command", |h| popup(h).contains("/model"));
    h.keys("RET");
    assert!(h.buffer(&name).ends_with("\n/model"));
    h.keys("RET");
    wait(&mut h, "the model choices", |h| {
        h.screen().contains("Model (Fast)")
    });
    h.type_text("Slow").keys("RET");
    wait(&mut h, "effort choices for Slow", |h| {
        h.screen().contains("Reasoning effort (Low)")
    });
    h.type_text("High").keys("RET");
    wait(&mut h, "the selected model and its effort", |h| {
        h.buffer(&name).contains("Slow · High · Ask")
    });
    assert!(h.buffer(&name).contains("Attached: @notes.txt"));
    assert!(!h.buffer(&name).contains("/model"));
    let messages = recorded(&record);
    assert!(!messages.iter().any(|m| m["method"] == "session/prompt"));
    let changes: Vec<_> = messages
        .iter()
        .filter(|m| m["method"] == "session/set_config_option")
        .map(|m| json!([m["params"]["configId"], m["params"]["value"]]))
        .collect();
    assert_eq!(
        changes,
        [json!(["model", "slow"]), json!(["reasoning_effort", "high"])]
    );
}

#[test]
fn reselecting_the_current_model_can_change_just_the_effort() {
    let Some((mut h, record)) = setup("claude-options") else {
        return;
    };
    let session = start(&mut h);
    let name = h.update(|cx| session.name(cx.editor()));
    h.type_text("/model").keys("C-c C-c");
    wait(&mut h, "the default model", |h| {
        h.screen().contains("Model (Default")
    });
    h.keys("RET");
    wait(&mut h, "the current effort", |h| {
        h.screen().contains("Effort (Xhigh)")
    });
    h.type_text("Max").keys("RET");
    wait(&mut h, "Max effort", |h| h.buffer(&name).contains("Max · Auto"));
    let messages = recorded(&record);
    assert!(!messages.iter().any(|m| m["method"] == "session/prompt"));
    let mut changes = messages
        .iter()
        .filter(|m| m["method"] == "session/set_config_option");
    let change = changes.next().expect("effort change");
    assert_eq!(change["params"]["configId"], "effort");
    assert_eq!(change["params"]["value"], "max");
    assert!(changes.next().is_none());
}

#[test]
fn cancelling_effort_keeps_the_model_and_a_model_without_effort_needs_no_second_choice() {
    let Some((mut h, record)) = setup("options") else {
        return;
    };
    let session = start(&mut h);
    let name = h.update(|cx| session.name(cx.editor()));
    h.type_text("/model").keys("C-c C-c");
    wait(&mut h, "models", |h| h.screen().contains("Model (Fast)"));
    h.type_text("Slow").keys("RET");
    wait(&mut h, "effort", |h| {
        h.screen().contains("Reasoning effort (Low)")
    });
    h.keys("C-g");
    assert!(h.buffer(&name).contains("Slow · Low · Ask"));
    // Slow is the second model in the adapter's list. Return keeps it.
    h.type_text("/model").keys("C-c C-c");
    wait(&mut h, "models", |h| h.screen().contains("Model (Slow)"));
    h.keys("RET");
    wait(&mut h, "effort again", |h| {
        h.screen().contains("Reasoning effort (Low)")
    });
    h.keys("C-g");
    h.type_text("/model").keys("C-c C-c");
    wait(&mut h, "models", |h| h.screen().contains("Model (Slow)"));
    h.type_text("Fast").keys("RET");
    wait(&mut h, "Fast", |h| h.buffer(&name).contains("Fast · Ask"));
    h.type_text("a new draft");
    assert!(h.buffer(&name).ends_with("\na new draft"));
    assert!(
        !recorded(&record)
            .iter()
            .any(|m| m["method"] == "session/prompt" || m["params"]["configId"] == "reasoning_effort")
    );
}

#[test]
fn a_late_model_reply_offers_confirmed_effort_unless_the_user_started_a_draft() {
    for typing in [false, true] {
        let Some((mut h, _)) = setup("options") else {
            return;
        };
        let marker = h.path("confirm-model");
        set_adapter(
            &mut h,
            &fake().expect("adapter"),
            &["--scenario", "options", "--marker", &marker.to_string_lossy()],
        );
        let session = start(&mut h);
        let name = h.update(|cx| session.name(cx.editor()));
        h.type_text("/model").keys("C-c C-c");
        wait(&mut h, "models", |h| h.screen().contains("Model (Fast)"));
        h.type_text("Slow").keys("RET");
        wait(&mut h, "early model report", |h| {
            h.buffer(&name).contains("Slow · Low · Ask")
        });
        assert!(!h.screen().contains("Reasoning effort (Low)"));
        // Advance past the input gate, when typing goes to the composer again.
        h.advance(std::time::Duration::from_millis(500));
        if typing {
            h.type_text("new draft");
            assert!(h.buffer(&name).ends_with("\nnew draft"), "{}", h.screen());
        }
        std::fs::write(marker, "").expect("release the model response");
        wait(&mut h, "confirmed model", |h| {
            h.buffer(&name).contains("Slow · High · Ask")
        });
        if typing {
            h.type_text(" continues");
            assert!(
                h.buffer(&name).ends_with("\nnew draft continues"),
                "{}",
                h.screen()
            );
        } else {
            wait(&mut h, "the confirmed effort", |h| {
                h.screen().contains("Reasoning effort (High)")
            });
            h.keys("C-g");
        }
    }
}

#[test]
fn an_unavailable_or_cancelled_model_choice_leaves_the_prompt_unsent() {
    for scenario in ["modes-only", "options"] {
        let Some((mut h, record)) = setup(scenario) else {
            return;
        };
        let thread = thread_of(&start(&mut h));
        h.type_text("/model").keys("C-c C-c");
        if scenario == "options" {
            wait(&mut h, "the model choices", |h| {
                h.screen().contains("Model (Fast)")
            });
            h.keys("C-g");
        } else {
            assert!(said(&h, "offers no models"));
        }
        assert!(thread_text(&mut h, thread).ends_with("\n/model"));
        assert!(!recorded(&record).iter().any(|m| {
            matches!(
                m["method"].as_str(),
                Some("session/prompt" | "session/set_config_option")
            )
        }));
    }
}

#[test]
fn the_model_command_during_a_turn_stays_in_the_prompt() {
    let Some((mut h, _)) = setup("options") else {
        return;
    };
    let thread = thread_of(&start(&mut h));
    h.type_text("/script permission").keys("C-c C-c");
    wait_state(&mut h, AgentState::Blocked);
    h.type_text("/model").keys("C-c C-c");
    assert!(said(&h, "Wait for the turn to end before changing settings"));
    let text = thread_text(&mut h, thread);
    assert!(text.ends_with("\n/model"));
    assert!(!text.contains("Queued:"));
}

#[test]
fn settings_wait_for_an_async_question_even_after_its_turn_ends() {
    let Some((mut h, record)) = setup("options") else {
        return;
    };
    let first = start(&mut h);
    let name = h.update(|cx| first.name(cx.editor()));
    let marker = h.path("finish");
    h.type_text(&format!("/script elicit-async-end {}", marker.display()))
        .keys("C-c C-c");
    wait_state(&mut h, AgentState::Blocked);
    std::fs::write(marker, "").expect("end the turn");
    wait(&mut h, "the turn ended", |h| {
        h.buffer(&name).contains("Turn complete.")
    });
    let message = "Answer or cancel the agent's question before changing settings";
    run(&mut h, "agents.next_mode");
    assert!(said(&h, message));
    run(&mut h, "agents.change_setting");
    assert!(!h.screen().contains("Change setting:"));
    h.type_text("/model").keys("C-c C-c");
    assert!(!h.screen().contains("Model (Fast)"));
    assert!(h.buffer(&name).ends_with("\n/model"));
    assert!(h.buffer(&name).contains("Include examples?"));
    run(&mut h, "agents.cancel");
    wait(&mut h, "dismissed question", |h| {
        h.buffer(&name).contains("Form reply:")
    });
    assert!(!recorded(&record).iter().any(|m| matches!(
        m["method"].as_str(),
        Some("session/set_mode" | "session/set_config_option")
    )));
    run(&mut h, "agents.next_mode");
    wait(&mut h, "mode change after dismissal", |h| {
        h.buffer(&name).contains("· Code")
    });
}

#[test]
fn quitting_an_acp_agent_asks_before_ending_it_and_keeps_the_transcript() {
    let Some((mut h, record)) = setup("options") else {
        return;
    };
    let session = start(&mut h);
    let thread = thread_of(&session);
    h.type_text("hello").keys("RET");
    wait_state(&mut h, AgentState::Done);
    h.type_text("/qu");
    wait(&mut h, "the quit command", |h| popup(h).contains("/quit"));
    h.keys("RET");
    for answer in ["n", "y"] {
        assert!(thread_text(&mut h, thread).ends_with("\n/quit"));
        h.keys("RET");
        wait(&mut h, "confirmation", |h| h.screen().contains("Kill agent"));
        h.keys(answer);
    }
    wait(&mut h, "the agent and its adapter ended", |h| {
        acp(h).is_none() && jobs_of(h, &session).is_empty()
    });
    let text = thread_text(&mut h, thread);
    assert!(text.contains("You said: hello"));
    assert!(!text.contains("/quit"));
    assert!(recorded(&record).iter().any(|m| m["method"] == "session/close"));
    assert_eq!(
        recorded(&record)
            .iter()
            .filter(|m| m["method"] == "session/prompt")
            .count(),
        1
    );
}

#[test]
fn the_agents_model_and_quit_commands_take_precedence() {
    let Some((mut h, record)) = setup("options") else {
        return;
    };
    start(&mut h);
    offer(&mut h, "model quit");
    for command in ["/model", "/quit"] {
        h.type_text("/");
        wait(&mut h, "the agent's command", |h| popup(h).contains(command));
        assert_eq!(popup(&h).matches(command).count(), 1);
        h.type_text(&command[1..]).keys("C-c C-c");
        wait(&mut h, "the agent received its command", |_| {
            recorded(&record)
                .iter()
                .any(|m| m["params"]["prompt"][0]["text"] == command)
        });
        wait_state(&mut h, AgentState::Done);
    }
}

#[test]
fn bare_command_prefixes_do_not_shadow_real_completions() {
    let Some((mut h, _)) = setup("ok") else { return };
    let thread = thread_of(&start(&mut h));
    offer(&mut h, "/ /// review $ $docs");
    for (prefix, command) in [("/", "/review"), ("$", "$docs")] {
        h.type_text(prefix);
        wait(&mut h, command, |h| popup(h).contains(command));
        h.keys("RET");
        assert!(thread_text(&mut h, thread).ends_with(command));
        h.keys("C-c C-k");
    }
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
fn a_command_list_update_refreshes_the_filter_and_leaves_arguments_alone() {
    let Some((mut h, _)) = setup("ok") else {
        return;
    };
    let thread = thread_of(&start(&mut h));
    offer(&mut h, "read review");
    h.type_text("/ /");
    lua(
        &mut h,
        "local v = ned.view.current(); local at = v.buffer:len(); v:set_selections({at - 2, at})",
    );
    h.type_text("r");
    wait(&mut h, "commands", |h| popup(h).contains("/review"));
    h.keys("M-SPC").type_text("e");
    assert!(thread_text(&mut h, thread).ends_with("\n/r e /r e"));
    offer(&mut h, "read review reset");
    assert!(popup(&h).contains("/reset"));
    h.type_text("set").keys("TAB");
    assert!(thread_text(&mut h, thread).ends_with("\n/reset /r"));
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
fn stopped_threads_offer_only_commands_that_can_start_fresh() {
    let Some((mut h, _)) = setup("commands") else {
        return;
    };
    let first = start(&mut h);
    h.update(|cx| ned_agents::hub::kill(cx, first.id)).expect("stop");
    wait(&mut h, "stopped", |h| acp(h).is_none());
    h.type_text("/");
    wait(&mut h, "local commands", |h| popup(h).contains("/clear"));
    let choices = popup(&h);
    assert!(choices.contains("/new"));
    for command in ["/model", "/quit", "/review"] {
        assert!(!choices.contains(command), "{choices}");
    }
    h.type_text("ne").keys("RET");
    assert!(thread_text(&mut h, thread_of(&first)).ends_with("\n/new"));
    assert!(acp(&h).is_none());
    h.keys("RET");
    let fresh = wait_state(&mut h, AgentState::Idle);
    assert_eq!(thread_of(&fresh), thread_of(&first));
    assert!(!thread_text(&mut h, thread_of(&fresh)).contains("/new"));
}

#[test]
fn starting_fresh_by_name_keeps_a_slash_draft_and_its_attachments() {
    let Some((mut h, record)) = setup("ok") else {
        return;
    };
    let original = start(&mut h);
    let thread = thread_of(&original);
    let files = Context::Files(vec![(h.path("notes.txt"), "notes.txt".into())]);
    h.update(|cx| context::deliver(cx, original.id, &files))
        .expect("attached");
    h.type_text("/new");
    run(&mut h, "agents.new_conversation");
    wait(&mut h, "new conversation", |h| {
        acp(h).is_some_and(|s| s.id != original.id && s.state == AgentState::Idle)
    });
    assert!(thread_text(&mut h, thread).ends_with("Attached: @notes.txt\n/new"));
    assert!(!recorded(&record).iter().any(|m| m["method"] == "session/prompt"));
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
fn a_removed_custom_adapter_leaves_an_editable_draft_that_can_reconnect() {
    let Some((mut h, _)) = setup("options") else {
        return;
    };
    let first = start(&mut h);
    h.type_text("keep this");
    lua(
        &mut h,
        "ned.tab.new { name = 'notes', buffer = ned.buffer.get('scratch') }",
    );
    let mut doc = capture(&h);
    let saved = doc.buffers.iter_mut().find(|b| b.kind == "agent").expect("agent");
    saved.data["acp"] = json!("helper");

    let (mut restored, record) = setup("options").expect("new editor");
    restore_doc(&mut restored, &doc);
    lua(&mut restored, "ned.tab.select(1)");
    wait(&mut restored, "offline thread", |h| {
        h.screen().contains("Reconnect")
    });
    assert!(restored.screen().contains("no entry for helper"));
    assert!(acp(&restored).is_none() && !record.exists());
    restored.type_text(" draft");
    lua(
        &mut restored,
        "local adapters = ned.opt.agents.acp_adapters
         adapters.helper = adapters.codex
         ned.opt.agents.acp_adapters = adapters",
    );
    run(&mut restored, "agents.acp_retry");
    answer_trust(&mut restored, "y");
    let resumed = wait_state(&mut restored, AgentState::Idle);
    assert_eq!(resumed.native_id, first.native_id);
    assert!(thread_text(&mut restored, thread_of(&resumed)).ends_with("keep this draft"));
    let requests = recorded(&record);
    assert!(requests.iter().any(|m| m["method"] == "session/load"));
    assert!(!requests.iter().any(|m| m["method"] == "session/new"));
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
fn a_replacement_list_retires_old_choices_only_for_that_conversation() {
    let Some((mut h, _)) = setup("options") else {
        return;
    };
    let first = start(&mut h);
    let name = h.update(|cx| first.name(cx.editor()));
    choose(&mut h, "Model", "Fast", "Slow");
    wait(&mut h, "Slow", |h| h.buffer(&name).contains("Slow · Low"));
    choose(&mut h, "Reasoning effort", "Low", "High");
    wait(&mut h, "High", |h| h.buffer(&name).contains("Slow · High"));
    h.type_text("/script options-ask").keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    assert!(h.buffer(&name).contains("Fast · Ask"));
    h.type_text("/script exit-mid-prompt").keys("C-c C-c");
    wait(&mut h, "disconnect", |h| h.buffer(&name).contains("Reconnect"));
    run(&mut h, "agents.acp_retry");
    wait_state(&mut h, AgentState::Idle);
    assert!(h.buffer(&name).contains("Fast · Ask"), "{}", h.buffer(&name));
    run(&mut h, "agents.new_here");
    wait(&mut h, "the user's defaults", |h| {
        h.screen().contains("Slow · High · Ask")
    });
}

#[test]
fn starting_fresh_after_a_stop_keeps_the_models_reset_without_changing_defaults() {
    let Some((mut h, _)) = setup("options") else {
        return;
    };
    let first = start(&mut h);
    let name = h.update(|cx| first.name(cx.editor()));
    choose(&mut h, "Model", "Fast", "Slow");
    wait(&mut h, "Slow", |h| h.buffer(&name).contains("Slow · Low"));
    choose(&mut h, "Reasoning effort", "Low", "High");
    wait(&mut h, "High", |h| h.buffer(&name).contains("Slow · High"));
    h.type_text("/script options-ask").keys("C-c C-c");
    wait_state(&mut h, AgentState::Done);
    assert!(h.buffer(&name).contains("Fast · Ask"));
    h.update(|cx| ned_agents::hub::kill(cx, first.id)).expect("stop");
    wait(&mut h, "stopped", |h| acp(h).is_none());
    let doc = h
        .core()
        .read(|r| record::capture(r.editor()).doc)
        .expect("capture");
    let saved = doc.buffers.iter().find(|b| b.kind == "agent").expect("agent");
    assert_eq!(saved.data["modelAndEffort"], json!({"model": "fast"}));
    assert!(saved.data["settings"].get("model").is_none());
    assert!(saved.data["settings"].get("reasoning_effort").is_none());
    run(&mut h, "agents.new_conversation");
    wait_state(&mut h, AgentState::Idle);
    assert!(h.buffer(&name).contains("Fast · Ask"), "{}", h.buffer(&name));
    run(&mut h, "agents.new_here");
    wait(&mut h, "the user's defaults", |h| {
        h.screen().contains("Slow · High · Ask")
    });
}

#[test]
fn starting_fresh_from_a_stopped_conversation_leaves_its_toggles_behind() {
    let Some((mut h, _)) = setup("claude-options") else {
        return;
    };
    let first = start(&mut h);
    let name = h.update(|cx| first.name(cx.editor()));
    choose(&mut h, "Ultracode", "Off", "On");
    wait(&mut h, "Ultracode", |h| {
        h.buffer(&name).contains("Xhigh · Ultracode · Auto")
    });
    choose(&mut h, "Fast mode", "Off", "On");
    wait(&mut h, "Fast mode", |h| {
        h.buffer(&name).contains("Ultracode · Fast mode · Auto")
    });
    h.update(|cx| ned_agents::hub::kill(cx, first.id)).expect("stop");
    wait(&mut h, "stopped", |h| acp(h).is_none());
    run(&mut h, "agents.new_conversation");
    wait_state(&mut h, AgentState::Idle);
    assert!(h.buffer(&name).contains("Xhigh · Auto"), "{}", h.buffer(&name));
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
    let marker = h.path("refuse-now");
    set_adapter(
        &mut h,
        &adapter,
        &["--scenario", "refuse-mode", "--marker", &marker.to_string_lossy()],
    );
    run(&mut h, "agents.acp_retry");
    let resumed = wait_state(&mut h, AgentState::Idle);
    choose(&mut h, "Mode", "Code", "Code");
    choose(&mut h, "Mode", "Code", "Ask");
    h.type_text("next").keys("C-c C-c");
    assert!(h.buffer(&name).contains("Queued: next"));
    std::fs::write(marker, "").expect("release the mode response");
    wait(&mut h, "refusal", |h| {
        h.buffer(&name).contains("Could not set mode ask")
    });
    assert!(h.buffer(&name).ends_with("next"));
    assert_eq!(acp(&h).expect("still connected").state, AgentState::Idle);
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
