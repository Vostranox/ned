// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Installing an ACP adapter with ned-test-acp as npm, node and the agent.

#![allow(clippy::expect_used, reason = "a failed fixture stops the test")]
#![allow(clippy::disallowed_methods, reason = "the test thread owns the fixture")]

mod acp;

use std::fs;
use std::path::{Path, PathBuf};

use acp::*;
use ned_agents::hub;
use ned_agents::session::AgentState;
use ned_app::headless::{Harness, HarnessOpts};

const SCRIPT: &str = "node_modules/@agentclientprotocol/codex-acp/dist/index.js";

fn executable(h: &Harness, name: &str) -> PathBuf {
    h.fixture()
        .path(&format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

fn adapter_dir(h: &Harness, kind: &str) -> PathBuf {
    h.isolation().dirs().data().join("agents").join(kind)
}

fn program(h: &Harness, name: &str) -> PathBuf {
    let binary = fake().expect("fake");
    let path = executable(h, name);
    fs::hard_link(&binary, &path)
        .or_else(|_| fs::copy(&binary, &path).map(drop))
        .expect("private program");
    path
}

fn setup() -> Option<(Harness, PathBuf)> {
    let mut h = harness_with(
        &[],
        HarnessOpts {
            cols: 240,
            ..HarnessOpts::default()
        },
    )?;
    let env = &h.core().services().env;
    env.set_user_var("PATH", Some(h.fixture().dir().as_os_str().to_owned()));
    env.set_exec_path(Vec::new(), Vec::new());
    program(&h, "codex");
    program(&h, "npm");
    program(&h, "node");
    lua(
        &mut h,
        "ned.opt.prompt.layout = 'list'
         ned.opt.agents.choose = true
         ned.opt.agents.acp_adapters = {}",
    );
    let dir = adapter_dir(&h, "codex");
    Some((h, dir))
}

fn choose(h: &mut Harness) {
    run(h, "agents.new_here");
    choose_codex(h);
}

fn choose_codex(h: &mut Harness) {
    wait(h, "offered Codex", |h| {
        h.screen().contains("Agent (") && h.screen().contains("codex")
    });
    h.keys("RET");
}

fn question(h: &mut Harness, verb: &str) {
    let prompt = format!("{verb} codex-acp 2.15.0 for Codex conversations?");
    wait(h, "asked", |h| h.screen().contains(&prompt));
}

fn check_start(h: &mut Harness, label: &str, command: &str) {
    let session = wait_state(h, AgentState::Idle);
    let messages = h.buffer("Messages");
    let start = format!("{label}: starting");
    let line = messages
        .lines()
        .rfind(|line| line.contains(&start))
        .expect("start");
    let expected = format!("{start} {command} in ");
    assert!(line.contains(&expected), "expected {expected:?} in {line:?}");
    h.update(|cx| hub::kill(cx, session.id)).expect("kill");
    wait(h, "ended", |h| {
        acp(h).is_none() && jobs_of(h, &session).is_empty()
    });
}

fn check_managed(h: &mut Harness, script: &Path) {
    let node = executable(h, "node");
    check_start(h, "Codex", &format!("{} {}", node.display(), script.display()));
}

#[test]
fn a_missing_codex_adapter_is_offered_for_install_after_folder_trust() {
    let Some((mut h, dir)) = setup() else { return };
    let path = program(&h, "codex-acp");
    choose(&mut h);
    wait(&mut h, "trust", |h| {
        h.screen().contains("Let Codex and other ACP agents")
    });
    fs::remove_file(path).expect("adapter disappears after discovery");
    answer_trust(&mut h, "y");
    question(&mut h, "Install");
    assert!(acp(&h).is_none());
    h.keys("y");
    check_managed(&mut h, &dir.join("2.15.0").join(SCRIPT));
}

#[test]
fn a_trusted_project_can_supply_the_adapter_after_its_path_changes_on_disk() {
    let Some((mut h, _)) = setup() else { return };
    fs::remove_file(executable(&h, "npm")).expect("remove npm");
    let root = h.fixture().dir().to_owned();
    let bin = root.join("bin");
    fs::create_dir(&bin).expect("project bin");
    program(&h, "bin/codex-acp");
    lua(
        &mut h,
        &format!(
            "ned.opt.project.trusted_dirs = {{ {} }}",
            quoted(&root.to_string_lossy())
        ),
    );
    let config = ".ned/project.toml";
    h.fixture()
        .write(config, "format = 1\n")
        .expect("initial settings");
    h.run("load project", move |core| async move {
        ned_core::project::root::named_project(&core, &root, false).await
    })
    .expect("loaded")
    .expect("project root");
    h.fixture()
        .write(config, &format!("[env]\nPATH = '{}'\n", bin.display()))
        .expect("external edit");
    choose(&mut h);
    answer_trust(&mut h, "y");
    check_start(&mut h, "Codex", "codex-acp");
}

#[test]
fn choosing_claude_after_opt_in_installs_and_runs_the_claude_adapter() {
    let Some((mut h, _)) = setup() else { return };
    program(&h, "claude");
    run(&mut h, "agents.install_adapter");
    wait(&mut h, "adapter choices", |h| {
        h.screen().contains("Install adapter for")
    });
    h.type_text("claude").keys("RET");
    wait(&mut h, "opt-in required", |h| {
        said(h, "Add claude to agents.use_acp first")
    });
    assert!(!adapter_dir(&h, "claude").exists());
    let args = lua(
        &mut h,
        "ned.opt.append('agents.use_acp', 'claude')
         return table.concat(ned.option.info('agents.acp_adapters').default.claude.args or {}, ' ')",
    );
    let args = args.as_str().expect("bundled Claude arguments");
    run(&mut h, "agents.new_here");
    wait(&mut h, "Claude choices", |h| {
        h.screen().contains("claude in a terminal") && h.screen().lines().any(|row| row.trim() == "claude")
    });
    h.type_text("claude").keys("RET");
    wait(&mut h, "trust", |h| h.screen().contains("Let Claude Agent"));
    h.advance(std::time::Duration::from_millis(500)).keys("M-y");
    wait(&mut h, "Claude install", |h| {
        let screen = h.screen();
        // Screen rows trim trailing spaces, so a wrap can split a word or replace a space.
        ["", " "].into_iter().any(|join| {
            let prompt = screen.replace('\n', join);
            prompt.contains("Install claude-agent-acp 0.117.1 for Claude Agent conversations")
                && prompt.contains("about 330 MB")
        })
    });
    assert_eq!(
        h.screen().contains("an Anthropic API key or a Console account"),
        args.split_whitespace().any(|arg| arg == "--hide-claude-auth")
    );
    h.keys("y");
    let dir = adapter_dir(&h, "claude").join("0.117.1");
    let node = executable(&h, "node");
    let script = dir.join("node_modules/@agentclientprotocol/claude-agent-acp/dist/index.js");
    let command = format!("{} {} {args}", node.display(), script.display());
    check_start(&mut h, "Claude Agent", command.trim_end());
    assert_eq!(
        fs::read_to_string(dir.join("package-lock.json")).expect("published lock"),
        include_str!("../../../runtime/agents/adapters/claude/package-lock.json")
    );
}

#[test]
fn install_and_start_then_decline_an_update_and_request_it_later() {
    let Some((mut h, dir)) = setup() else { return };
    choose(&mut h);
    answer_trust(&mut h, "y");
    question(&mut h, "Install");
    h.keys("y");
    let current = dir.join("2.15.0");
    check_managed(&mut h, &current.join(SCRIPT));
    assert_eq!(
        fs::read_to_string(current.join("package-lock.json")).expect("published lock"),
        include_str!("../../../runtime/agents/adapters/codex/package-lock.json")
    );
    let old = dir.join("2.14.0");
    fs::rename(&current, &old).expect("previous release");
    fs::remove_file(executable(&h, "codex")).expect("only the adapter remains");
    choose(&mut h);
    question(&mut h, "Update");
    h.keys("n");
    check_managed(&mut h, &old.join(SCRIPT));
    assert!(!current.exists());
    run(&mut h, "agents.install_adapter");
    wait(&mut h, "adapter choices", |h| {
        h.screen().contains("Install adapter for")
    });
    h.type_text("codex").keys("RET");
    question(&mut h, "Update");
    h.keys("y");
    wait(&mut h, "updated", |_| {
        current.join(SCRIPT).is_file() && !old.exists()
    });
}

#[test]
fn declining_does_nothing_and_a_missing_npm_explains_the_terminal_option() {
    let Some((mut h, dir)) = setup() else { return };
    for _ in 0..2 {
        choose(&mut h);
        answer_trust(&mut h, "y");
        question(&mut h, "Install");
        h.keys("n");
        assert!(!dir.exists() && acp(&h).is_none());
    }
    fs::remove_file(executable(&h, "npm")).expect("remove npm");
    choose(&mut h);
    answer_trust(&mut h, "y");
    wait(&mut h, "Node.js needed", |h| said(h, "Node.js with npm"));
    assert!(said(&h, "Codex runs in a terminal"));
}

fn hold_install(h: &mut Harness, dir: &Path, command: &str) {
    h.core()
        .services()
        .env
        .set_user_var("NED_TEST_NPM", Some("wait".into()));
    run(h, command);
    choose_codex(h);
    answer_trust(h, "y");
    question(h, "Install");
    h.keys("y");
    wait(h, "npm wrote the script", |_| {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.path().join(SCRIPT).is_file())
    });
}

#[test]
fn typing_before_the_install_question_is_displayed_cannot_accept_it() {
    use ned_core::prompt::buffer;

    let Some((mut h, dir)) = setup() else { return };
    choose(&mut h);
    wait(&mut h, "folder question", |h| h.screen().contains("Let Codex"));
    h.advance(ned_core::prompt::choice::REST)
        .hold_snapshots(true)
        .keys("M-y");
    wait(&mut h, "unseen install question", |h| {
        h.core()
            .read(|r| {
                let ed = r.editor();
                let id = buffer::innermost(ed, ed.focused_frame()?)?;
                buffer::label(ed, id)
            })
            .expect("free")
            .is_some_and(|label| label.contains("Install codex-acp"))
    });
    h.keys("SPC , . y").hold_snapshots(false).settle();
    question(&mut h, "Install");
    h.keys("n");
    assert!(!dir.exists() && acp(&h).is_none());
}

#[test]
fn a_folder_answer_cannot_move_the_install_question_to_another_buffer() {
    use ned_core::buffer::{BufferKind, BufferSpec};
    use ned_core::prompt::buffer;

    let Some((mut h, dir)) = setup() else { return };
    choose(&mut h);
    wait(&mut h, "folder question", |h| h.screen().contains("Let Codex"));
    let start = h.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("frame");
        let id = buffer::innermost(ed, frame).expect("trust");
        let view = ned_core::list::target::selected_window(ed).expect("source window");
        let other = ed.create_buffer(BufferSpec::new("other", BufferKind::Scratch));
        ed.show_buffer(view, other);
        buffer::asker_inv(ed, id).expect("start")
    });
    answer_trust(&mut h, "y");
    wait(&mut h, "start cancelled", |h| {
        h.core().update(|cx| !cx.is_running(start)).expect("free")
    });
    h.type_text("yes, keep typing.");
    assert_eq!(h.buffer("other"), "yes, keep typing.");
    assert!(!dir.exists() && acp(&h).is_none());
}

#[test]
fn leaving_during_install_keeps_typing_in_the_new_buffer() {
    use ned_core::buffer::{BufferKind, BufferSpec};

    let Some((mut h, dir)) = setup() else { return };
    hold_install(&mut h, &dir, "agents.new_here");
    h.update(|cx| {
        let ed = cx.editor();
        let view = ned_core::list::target::selected_window(ed).expect("source window");
        let other = ed.create_buffer(BufferSpec::new("other", BufferKind::Scratch));
        ed.show_buffer(view, other);
    });
    h.type_text("during");
    fs::write(dir.join("release"), "").expect("let npm finish");
    wait_state(&mut h, AgentState::Idle);
    h.type_text(" and after");
    assert_eq!(h.buffer("other"), "during and after");
    assert!(h.update(|cx| cx.editor().prompts.is_empty()));
    assert!(said(&h, "Codex: ready"));
}

#[test]
fn completing_an_older_send_keeps_its_context_but_preserves_the_newer_target() {
    let Some((mut h, dir)) = setup() else { return };
    let select = "ned.window.current():set_selections({{mark = 0, head = 4}}, {region = 'active'})";
    h.type_text("code");
    lua(&mut h, select);
    hold_install(&mut h, &dir, "agents.send");

    lua(
        &mut h,
        "ned.opt.agents.choose = false; ned.opt.agents.new_sends_region = false",
    );
    set_adapter(&mut h, &fake().expect("adapter"), &[]);
    let newer = start(&mut h);
    let name = h.update(|cx| newer.name(cx.editor()));
    run(&mut h, "live.back");
    run(&mut h, "agents.send_target");
    wait(&mut h, "new target", |h| {
        let screen = h.screen();
        screen.lines().any(|row| row.starts_with("Send to agent ")) && screen.contains(&name)
    });
    h.type_text(&name).keys("RET");
    wait(&mut h, "chosen", |h| said(h, &format!("Send target: {name}")));
    fs::write(dir.join("release"), "").expect("let npm finish");
    wait(&mut h, "both agents", |h| {
        h.core()
            .read(|r| {
                hub::sessions(r.editor())
                    .iter()
                    .filter(|s| s.state == AgentState::Idle)
                    .count()
                    == 2
            })
            .expect("sessions")
    });
    let older = h
        .update(|cx| hub::sessions(cx.editor()).into_iter().find(|s| s.id != newer.id))
        .expect("older");
    assert!(thread_text(&mut h, thread_of(&older)).contains("Attached:"));
    assert!(!h.buffer(&name).contains("Attached:"));
    lua(&mut h, select);
    run(&mut h, "agents.send");
    wait(&mut h, "next context on the chosen agent", |h| {
        h.buffer(&name).contains("Attached:")
    });
}

#[test]
fn stopping_installation_twice_leaves_a_working_agent_alone() {
    for from_file in [false, true] {
        let Some((mut h, _)) = setup() else { return };
        use_scheme(&mut h, "emacs");
        let log = h.fixture().dir().join("turn.jsonl");
        set_adapter(
            &mut h,
            &fake().expect("adapter"),
            &["--record", &log.to_string_lossy()],
        );
        lua(&mut h, "ned.opt.agents.choose = false");
        start(&mut h);
        h.type_text("/script cancel-ok").keys("RET");
        wait(&mut h, "working", |h| h.screen().contains("  working"));
        lua(
            &mut h,
            "ned.opt.agents.choose = true; ned.opt.agents.acp_adapters = {}",
        );
        h.core()
            .services()
            .env
            .set_user_var("NED_TEST_NPM", Some("wait".into()));
        if from_file {
            h.fixture().write("notes.txt", "notes").expect("file");
            open_file(&mut h, "notes.txt");
            run(&mut h, "agents.install_adapter");
            wait(&mut h, "adapter choices", |h| {
                h.screen().contains("Install adapter for")
            });
            h.type_text("codex").keys("RET");
        } else {
            choose(&mut h);
        }
        question(&mut h, "Install");
        h.keys("y");
        wait(&mut h, "installing", |h| {
            h.echo().is_some_and(|s| s.contains("Installing codex-acp"))
        });
        assert!(!h.echo().expect("install notice").contains("to stop"));
        if from_file {
            choose(&mut h);
            wait(&mut h, "installer busy", |h| {
                said(h, "An adapter is being installed")
            });
        }
        run(&mut h, "agents.install_cancel");
        wait(&mut h, "installer stopped", |h| {
            said(h, "Stopped installing codex-acp")
        });
        run(&mut h, "agents.install_cancel");
        assert_eq!(acp(&h).expect("conversation").state, AgentState::Working);
        assert!(!recorded(&log).iter().any(|msg| msg["method"] == "session/cancel"));
    }
}

#[test]
fn cancelling_a_queued_prompt_during_startup_leaves_the_installation_running() {
    let Some((mut h, dir)) = setup() else { return };
    hold_install(&mut h, &dir, "agents.new_here");
    lua(&mut h, "ned.opt.agents.choose = false");
    set_adapter(
        &mut h,
        &fake().expect("adapter"),
        &["--scenario", "slow-init", "--delay-ms", "60000"],
    );
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    wait(&mut h, "starting", |h| acp(h).is_some());
    let b = thread_of(&acp(&h).expect("starting"));
    h.type_text("wait for me").keys("C-c C-c");
    assert!(thread_text(&mut h, b).contains("Queued: wait for me"));
    h.keys("C-c C-k");
    wait(&mut h, "agent stopped", |h| acp(h).is_none());
    assert!(thread_text(&mut h, b).ends_with("wait for me"));
    assert!(!said(&h, "Stopped installing codex-acp"));
    run(&mut h, "agents.cancel");
    wait(&mut h, "installer stopped", |h| {
        said(h, "Stopped installing codex-acp")
    });
}

#[test]
fn cancel_and_failure_publish_nothing_even_after_npm_has_written_the_script() {
    let Some((mut h, dir)) = setup() else { return };
    hold_install(&mut h, &dir, "agents.new_here");
    assert!(!dir.join("2.15.0").exists());
    run(&mut h, "agents.cancel");
    wait(&mut h, "stopped", |h| said(h, "Stopped installing codex-acp"));
    assert_eq!(fs::read_dir(&dir).expect("folder").count(), 0);
    let abandoned = dir.join(".install-abandoned").join(SCRIPT);
    fs::create_dir_all(abandoned.parent().expect("dist")).expect("abandoned install");
    fs::write(abandoned, "unfinished").expect("partial script");
    h.core()
        .services()
        .env
        .set_user_var("NED_TEST_NPM", Some("fail".into()));
    choose(&mut h);
    answer_trust(&mut h, "y");
    question(&mut h, "Install");
    h.keys("y");
    wait(&mut h, "reported npm output", |h| {
        said(h, r"fake npm: \u{1b}[31moffline")
    });
    assert!(acp(&h).is_none() && !dir.join("2.15.0").exists());
}

#[test]
fn automatic_starts_prefer_the_configured_program_then_path_then_neds_copy() {
    let Some((mut h, dir)) = setup() else { return };
    let old = dir.join("2.14.0").join(SCRIPT);
    fs::create_dir_all(old.parent().expect("dist")).expect("old folder");
    fs::write(&old, "fake adapter").expect("old script");
    let path = program(&h, "codex-acp");
    let own = program(&h, "mine");
    lua(&mut h, "ned.opt.agents.choose = false");
    set_adapter(&mut h, &own, &[]);
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    check_start(&mut h, "Codex", &own.to_string_lossy());
    lua(&mut h, "ned.opt.agents.acp_adapters = {}");
    run(&mut h, "agents.new_here");
    check_start(&mut h, "Codex", "codex-acp");
    fs::remove_file(path).expect("remove PATH adapter");
    run(&mut h, "agents.new_here");
    check_managed(&mut h, &old);
}
