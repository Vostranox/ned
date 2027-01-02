// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Use the adapter's record to distinguish what was sent from what is still queued in the editor.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs, never on the core"
)]

mod acp;

use std::path::PathBuf;
use std::time::Duration;

use acp::*;
use ned_agents::api::{self, AgentError, PromptWait, SETTLED};
use ned_agents::hub;
use ned_agents::session::{AgentSession, AgentState, WaitFor};
use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::{BufferId, CancelToken};
use ned_term::manager::Placement;
use serde_json::{Value as Json, json};

struct Running {
    h: Harness,
    session: AgentSession,
    thread: BufferId,
    record: PathBuf,
}

fn running_with(scenario: &str, files: &[(&str, &str)]) -> Option<Running> {
    let files = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()));
    let opts = HarnessOpts {
        files: files.collect(),
        ..HarnessOpts::default()
    };
    let mut h = harness_with(&[], opts)?;
    // Keep the recording outside the project so it can't appear among the agent's files.
    let record = h.fixture().dir().join("record.jsonl");
    let args = ["--scenario", scenario, "--record", &record.to_string_lossy()];
    set_adapter(&mut h, &fake().expect("the fake"), &args);
    let session = start(&mut h);
    let thread = thread_of(&session);
    Some(Running {
        h,
        session,
        thread,
        record,
    })
}

fn running() -> Option<Running> {
    running_with("ok", &[])
}

impl Running {
    /// A newline in `Harness::type_text` presses Enter, which sends the prompt.
    fn type_prompt(&mut self, text: &str) {
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 {
                self.h.keys("S-RET");
            }
            self.h.type_text(line);
        }
    }

    fn prompt(&mut self, text: &str) {
        self.type_prompt(text);
        self.h.keys("C-c C-c");
    }

    fn api_prompt(&mut self, text: &str) {
        api_prompt(&mut self.h, self.session.id, text.to_owned());
    }

    fn text(&mut self) -> String {
        thread_text(&mut self.h, self.thread)
    }

    fn state(&self) -> AgentState {
        acp(&self.h).expect("the session").state
    }

    fn wait_text(&mut self, text: &str) {
        let name = self.name();
        wait(&mut self.h, &format!("{text:?} in the thread"), |h| {
            h.buffer(&name).contains(text)
        });
    }

    fn wait_state(&mut self, state: AgentState) {
        wait_state(&mut self.h, state);
    }

    fn name(&mut self) -> String {
        let session = self.session.clone();
        self.h.update(|cx| session.name(cx.editor()))
    }

    fn prompts(&self) -> Vec<Json> {
        recorded(&self.record)
            .into_iter()
            .filter(|message| message["method"] == "session/prompt")
            .map(|message| message["params"]["prompt"].clone())
            .collect()
    }

    fn answers(&self) -> Vec<Json> {
        recorded(&self.record)
            .into_iter()
            .filter(|message| message.get("method").is_none() && message.get("id").is_some())
            .collect()
    }

    fn wait_prompts(&mut self, count: usize) -> Vec<Json> {
        let record = self.record.clone();
        wait(&mut self.h, &format!("{count} prompts"), |_| {
            let sent = recorded(&record);
            sent.iter().filter(|m| m["method"] == "session/prompt").count() >= count
        });
        self.prompts()
    }

    fn chosen(&self) -> Vec<String> {
        self.answers()
            .iter()
            .filter_map(|answer| answer["result"]["outcome"]["optionId"].as_str())
            .map(str::to_owned)
            .collect()
    }

    fn show(&mut self) {
        run(&mut self.h, "agents.ask");
    }

    fn insert_in_scratch(&mut self, expected: &str) {
        lua(
            &mut self.h,
            "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
        );
        let end = self.h.buffer("scratch").len();
        point(&mut self.h, end);
        run(&mut self.h, "agents.insert_reply");
        wait(&mut self.h, "the full answer", |h| {
            h.buffer("scratch") == expected
        });
    }
}

fn point(h: &mut Harness, at: usize) {
    lua(
        h,
        &format!("ned.window.current():set_selections({{ {{ head = {at} }} }})"),
    );
}

#[test]
fn enter_sends_only_from_the_prompt_and_arrows_leave_edits_alone() {
    let Some(mut r) = running() else { return };
    let empty = r.text();
    r.h.keys("RET");
    assert_eq!(r.text(), empty);
    r.h.type_text("one").keys("S-RET").type_text("two");
    r.h.keys("M-RET").type_text("three").keys("C-j");
    ext::call(&mut r.h, "clip", "copy_elsewhere", vec!["four\nfive".into()]).expect("clipboard");
    run(&mut r.h, "clipboard.paste");
    let draft = "one\ntwo\nthree\nfour\nfive";
    assert!(r.text().ends_with(draft), "{}", r.text());
    assert_eq!(r.state(), AgentState::Idle);
    r.h.keys("RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.prompts()[0][0]["text"], draft);
    r.wait_text("You said: one");
    let sent = r.text();
    r.h.keys("<up>");
    assert_eq!(r.text(), format!("{sent}{draft}"));
    r.h.keys("<down>");
    assert_eq!(r.text(), sent);
    r.h.keys("<up>").type_text("!").keys("<down>");
    assert!(r.text().ends_with("five!"));
    point(&mut r.h, 0);
    r.h.keys("RET").type_text("?");
    assert!(r.text().ends_with("five!?"));
    lua(&mut r.h, "ned.modal.enter('normal')");
    r.h.keys("RET");
    assert_eq!(r.wait_prompts(2)[1][0]["text"], format!("{draft}!?"));
}

#[test]
fn a_fresh_conversation_asks_before_stopping_work() {
    let Some(mut r) = running_with("ok", &[("a.txt", "one\n")]) else {
        return;
    };
    r.prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    with_first_line(&mut r.h, "a.txt", "agents.send");
    r.wait_text("Attached: @a.txt#L1");
    r.show();
    r.h.type_text("draft");
    for answer in ["n", "y"] {
        run(&mut r.h, "agents.new_conversation");
        wait(&mut r.h, "asked", |h| h.screen().contains("Kill agent"));
        r.h.keys(answer);
        if answer == "n" {
            assert_eq!(r.state(), AgentState::Blocked);
            assert!(r.text().ends_with("draft"));
        }
    }
    let fresh = wait_state(&mut r.h, AgentState::Idle);
    assert_ne!(fresh.id, r.session.id);
    assert_eq!(thread_of(&fresh), r.thread);
    assert!(r.text().ends_with("Attached: @a.txt#L1\ndraft"));
    r.h.keys("C-c C-k");
    r.h.type_text("/clear").keys("RET");
    wait(&mut r.h, "fresh conversation", |h| {
        acp(h).is_some_and(|s| s.id != fresh.id && s.state == AgentState::Idle)
    });
    assert_eq!(r.text(), "\n");
}

#[test]
fn a_refusal_leaves_the_follow_up_in_history() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission-then-refusal");
    r.wait_state(AgentState::Blocked);
    r.prompt("follow up");
    r.wait_text("Queued: follow up");
    read_question(&mut r.h).keys("C-c C-d");
    r.wait_state(AgentState::Done);
    r.wait_text("Queued prompt not sent: the agent refused the turn before it.");
    assert_eq!(r.prompts().len(), 1);
    r.h.keys("M-p");
    assert!(r.text().ends_with("\nfollow up"));
}

#[test]
fn the_codex_log_omits_account_and_prompt_text_across_turns() {
    let Some(mut r) = running_with("codex", &[]) else {
        return;
    };
    r.prompt("Write a note and list the files.");
    r.wait_state(AgentState::Blocked);
    read_question(&mut r.h).keys("C-c C-y");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["allow_once"]);
    r.prompt("private follow-up");
    assert_eq!(r.wait_prompts(2).len(), 2);
    r.wait_state(AgentState::Done);
    let name = format!("{} ACP log", r.name());
    run(&mut r.h, "agents.acp_log");
    wait(&mut r.h, "the log", |h| {
        h.buffer(&name).contains("session/request_permission")
    });
    let log = r.h.buffer(&name);
    for method in ["_auth/status_update", "auth/status_update", "quota/status_update"] {
        let suffix = format!("  {method}");
        assert_eq!(log.lines().filter(|line| line.ends_with(&suffix)).count(), 1);
    }
    for private in ["accounts", "authStatus", "notes.txt", "private follow-up"] {
        assert!(!log.contains(private), "{log}");
    }
}

#[test]
fn a_prompt_typed_at_the_end_of_the_thread_goes_to_the_agent() {
    let Some(mut r) = running() else { return };
    assert_eq!(r.text(), "\n");
    r.type_prompt("fix it\nplease");
    assert!(r.text().ends_with("\nfix it\nplease"), "{}", r.text());
    r.h.keys("C-c C-c");
    wait(&mut r.h, "the prompt went out", |h| said(h, "codex: prompt sent"));
    assert!(
        r.text().ends_with('\n'),
        "the prompt is empty again: {}",
        r.text()
    );
    assert_eq!(
        r.wait_prompts(1),
        [json!([{"type": "text", "text": "fix it\nplease"}])]
    );
    r.wait_state(AgentState::Done);
    r.h.keys("C-c C-c");
    assert!(!said(&r.h, "The prompt is empty"));
    assert_eq!(r.prompts().len(), 1);
    assert_eq!(r.state(), AgentState::Done);
}

#[test]
fn writing_a_copy_keeps_the_conversation_and_its_draft() {
    let Some(mut r) = running() else { return };
    r.prompt("first");
    r.wait_state(AgentState::Done);
    r.h.type_text("second");
    let name = r.name();
    let path = r.h.path("conversation.txt");
    lua(
        &mut r.h,
        &format!(
            "ned.spawn(function() ned.command.run('file.write', {{ {} }}) end)",
            quoted(&path.to_string_lossy())
        ),
    );
    wait(&mut r.h, "conversation copy", |h| {
        h.fixture()
            .read("conversation.txt")
            .is_some_and(|text| text.contains("You said: first") && text.trim_end().ends_with("second"))
    });
    assert_eq!(r.name(), name);
    r.h.keys("M-p");
    assert!(r.text().ends_with("\nfirst"));
    run(&mut r.h, "composer.next");
    r.h.keys("C-c C-c");
    assert_eq!(r.wait_prompts(2)[1][0]["text"], "second");
}

#[test]
fn an_indented_prompt_reaches_the_agent_and_history_intact() {
    let Some(mut r) = running() else { return };
    let text = "\tmake\u{200b} test\u{202e}  \n";
    let end = r.text().len();
    r.h.update(|cx| {
        cx.edit(r.thread)
            .expect("draft")
            .insert(end, text)
            .expect("paste")
    });
    r.h.keys("C-c C-c");
    assert_eq!(r.wait_prompts(1)[0][0]["text"], text);
    r.wait_state(AgentState::Done);
    r.h.keys("M-p");
    assert!(r.text().ends_with(&format!("\n{text}")));
    r.insert_in_scratch("You said: \tmake\\u{200b} test\\u{202e}  \n");
}

#[test]
fn the_log_leaves_an_edited_buffer_with_its_title_alone() {
    use ned_core::buffer::BufferSpec;

    let Some(mut r) = running() else { return };
    let title = format!("{} ACP log", r.name());
    let other = r.h.update(|cx| {
        let b = cx.editor().create_buffer(BufferSpec::scratch(&title));
        cx.edit(b).expect("writable").insert(0, "mine").expect("edit");
        b
    });
    run(&mut r.h, "agents.acp_log");
    wait(&mut r.h, "a separate log", |h| h.screen().contains("initialize"));
    assert_eq!(thread_text(&mut r.h, other), "mine");
    r.show();
    run(&mut r.h, "agents.acp_log");
    let logs = r.h.update(|cx| {
        cx.editor()
            .buffers
            .iter()
            .filter(|(_, b)| &*b.props.kind == "acp-log")
            .count()
    });
    assert_eq!(logs, 1);
}

#[test]
fn a_reply_above_the_draft_does_not_break_yank_pop() {
    use ned_core::kill::KillEntry;

    let Some(mut r) = running() else { return };
    r.h.update(|cx| {
        cx.editor().kill.push(KillEntry::text("older"));
        cx.editor().kill.push(KillEntry::text("newer"));
    });
    r.h.keys("C-y");
    assert!(r.text().ends_with("\nnewer"));
    r.api_prompt("hello");
    r.wait_state(AgentState::Done);
    r.h.keys("M-y");
    assert!(r.text().ends_with("\nolder"), "{}", r.text());
}

#[test]
fn typing_above_the_prompt_continues_the_draft_but_deletion_stays_read_only() {
    let Some(mut r) = running() else { return };
    r.prompt("first");
    r.wait_state(AgentState::Done);
    r.wait_text("You said: first");
    let before = r.text();
    let end = before.len();
    for at in [0, 5, end - 2, end - 1] {
        point(&mut r.h, at);
        r.h.keys("C-d");
        assert_eq!(r.text(), before, "delete at {at}");
        r.h.type_text("x");
        assert_eq!(r.text(), format!("{before}x"), "typed at {at}");
        r.h.keys("C-c C-k");
    }
    point(&mut r.h, end);
    r.h.type_text("next");
    r.prompt("");
    r.h.type_text("half a tho");
    r.wait_state(AgentState::Done);
    r.h.type_text("ught");
    assert!(r.text().ends_with("\n\nhalf a thought"), "{}", r.text());
    r.h.keys("C-c C-k");
    assert!(r.text().ends_with("\n\n"), "discarded: {}", r.text());
}

#[test]
fn visible_reads_stop_before_the_draft_and_detection_requires_a_terminal() {
    let Some(mut r) = running() else { return };
    r.prompt("/script text");
    r.wait_state(AgentState::Done);
    r.wait_text("Hello, world");
    r.h.type_text("private draft");
    let id = r.session.id;
    r.h.run("read", move |core| async move {
        let text = api::read(&core, id, api::Source::Visible).await.expect("visible");
        assert!(
            text.contains("Hello, world") && !text.contains("private draft"),
            "{text}"
        );
        assert!(api::read(&core, id, api::Source::Detection).await.is_err());
    })
    .expect("read the window");
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    r.h.run("read", move |core| async move {
        assert!(api::read(&core, id, api::Source::Visible).await.is_err());
    })
    .expect("check the hidden window");
}

#[test]
fn request_jumps_skip_answers_and_tools_and_yank_returns_to_the_draft() {
    let Some(mut r) = running() else { return };
    r.prompt("first");
    r.wait_state(AgentState::Done);
    r.prompt("/script thought");
    r.wait_state(AgentState::Done);
    r.h.type_text("more ");
    for (command, request) in [
        ("agents.previous_request", "/script thought"),
        ("agents.previous_request", "first"),
        ("agents.next_request", "/script thought"),
    ] {
        run(&mut r.h, command);
        r.h.update(|cx| {
            let ed = cx.editor();
            ed.flush(r.thread);
            let view = &ed.views[ed.view_showing(r.thread).expect("thread window")];
            let text = ed.buffers.get(r.thread).expect("thread").text();
            let line = text.line_range(view.layout.top().block);
            assert_eq!(view.sels.primary().head, line.start);
            assert!(text.slice(line).to_string().contains(request));
        });
    }
    let thought = r.text().find("Thought for ").expect("thought");
    point(&mut r.h, thought);
    r.h.update(|cx| cx.editor().kill.push(ned_core::kill::KillEntry::text("context")));
    r.h.update(|cx| cx.editor().kill.push(ned_core::kill::KillEntry::text("detail")));
    r.h.keys("C-y");
    assert!(r.text().ends_with("more detail"));
    r.h.keys("M-y");
    assert!(r.text().ends_with("more context"));
}

#[test]
fn follow_ups_wait_together_for_the_running_turn() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    r.prompt("and the tests\nof it");
    assert!(r.text().contains("\nQueued: and the tests …\n"), "{}", r.text());
    assert!(said(&r.h, "prompt queued ("), "{}", r.h.buffer("Messages"));
    run(&mut r.h, "composer.cancel");
    assert!(said(&r.h, "Draft empty. The prompt is still queued"));
    r.prompt("a third");
    assert!(!said(&r.h, "has a queued prompt already"));
    assert!(r.text().ends_with("\nQueued: and the tests …\n"), "{}", r.text());
    assert_eq!(r.prompts().len(), 1);
    let finished = |h: &Harness| h.buffer("Messages").matches("codex finished").count();
    read_question(&mut r.h).keys("C-c C-y");
    let sent = r.wait_prompts(2);
    assert_eq!(
        sent[1],
        json!([{"type": "text", "text": "and the tests\nof it\n\na third"}])
    );
    r.wait_state(AgentState::Done);
    assert_eq!(acp(&r.h).expect("session").turn, 2);
    assert!(!r.text().contains("Queued:"), "{}", r.text());
    assert!(
        finished(&r.h) <= 1,
        "one end to announce: {}",
        r.h.buffer("Messages")
    );
}

#[test]
fn a_prompt_wait_ends_while_the_queued_turn_is_still_working() {
    let Some(mut r) = running() else { return };
    let id = r.session.id;
    let (send, result) = std::sync::mpsc::channel();
    r.h.run("prompt", move |core| async move {
        let until_done = PromptWait {
            until: vec![AgentState::Done],
            limit: Some(LIMIT),
        };
        let state = api::prompt(&core, id, "/script permission", Some(until_done)).await;
        send.send(state).expect("waiting");
    });
    let first = wait_state(&mut r.h, AgentState::Blocked).turn;
    r.prompt("/script cancel-ok");
    read_question(&mut r.h).keys("C-c C-y");
    r.wait_text("\n  working\n");
    assert_eq!(r.state(), AgentState::Working);
    assert_eq!(acp(&r.h).expect("second turn").turn, first + 1);
    wait(&mut r.h, "the first prompt's result", |_| {
        let Ok(state) = result.try_recv() else {
            return false;
        };
        assert!(matches!(state, Ok(AgentState::Done)), "{state:?}");
        true
    });
    run(&mut r.h, "agents.cancel");
}

#[test]
fn cancelling_a_scripted_follow_up_returns_only_the_users_attachment() {
    let Some(mut r) = running_with("ok", &[("a.txt", "one\ntwo\n")]) else {
        return;
    };
    r.prompt("/script cancel-ok");
    r.wait_text("\n  working\n");
    with_first_line(&mut r.h, "a.txt", "agents.send");
    r.wait_text("Attached: @a.txt#L1");
    r.show();
    r.api_prompt("follow up");
    r.wait_text("Queued: follow up (attached: @a.txt");
    let doc = capture(&r.h);
    let thread = doc.buffers.iter().find(|b| b.kind == "agent").expect("thread");
    assert_eq!(thread.data["draft"], "");
    assert_eq!(thread.data["attached"].as_array().unwrap().len(), 1);
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    assert!(!r.text().contains("follow up"));
    assert!(r.text().contains("Attached: @a.txt#L1"));
    r.h.advance(Duration::from_millis(500));
    r.prompt("retry");
    let sent = r.wait_prompts(2);
    assert_eq!(sent[1][0]["resource"]["text"], "one\n");
    assert_eq!(sent[1][1]["text"], "retry");
}

#[test]
fn cancelling_a_lua_follow_up_keeps_its_attachment_apart_from_the_newer_draft() {
    let Some(mut r) = running_with("ok", &[("a.txt", "one\n"), ("b.txt", "two\n")]) else {
        return;
    };
    r.prompt("/script cancel-ok");
    r.wait_text("\n  working\n");
    with_first_line(&mut r.h, "a.txt", "agents.send");
    r.wait_text("Attached: @a.txt#L1");
    r.show();
    lua(
        &mut r.h,
        "local agent = assert(ned.agents.current())
         sending = ned.spawn(function() agent:prompt('withdraw', { wait = true }) end)",
    );
    r.wait_text("Queued: withdraw (attached: @a.txt");
    r.type_prompt("later");
    with_first_line(&mut r.h, "b.txt", "agents.send");
    r.wait_text("Attached: @b.txt#L1");
    r.show();
    lua(&mut r.h, "sending:cancel()");
    r.wait_text("recalls unsent attachments.");
    assert_eq!(r.state(), AgentState::Working);
    assert!(!r.text().contains("withdraw"));
    assert!(r.text().ends_with("Attached: @b.txt#L1\nlater"));
    let doc = capture(&r.h);
    let thread = doc.buffers.iter().find(|b| b.kind == "agent").expect("thread");
    let recovered = thread.data["recovered"].as_array().expect("unsent attachment");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0]["draft"], "");
    assert_eq!(recovered[0]["attached"].as_array().map(Vec::len), Some(1));

    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    r.h.keys("M-p");
    assert!(r.text().ends_with("Attached: @a.txt#L1\n"));
    r.prompt("retry");
    r.wait_prompts(2);
    r.wait_state(AgentState::Done);
    assert!(r.text().ends_with("Attached: @b.txt#L1\nlater"));
    r.h.advance(Duration::from_millis(500)).keys("C-c C-c");
    let sent = r.wait_prompts(3);
    for (prompt, line, text) in [(&sent[1], "one\n", "retry"), (&sent[2], "two\n", "later")] {
        assert_eq!(prompt.as_array().map(Vec::len), Some(2));
        assert_eq!(prompt[0]["resource"]["text"], line);
        assert_eq!(prompt[1]["text"], text);
    }
}

#[test]
fn a_script_requeuing_a_recalled_attachment_saves_it_once() {
    let Some(mut r) = running_with("ok", &[("a.txt", "one\n")]) else {
        return;
    };
    r.prompt("/script cancel-ok");
    r.wait_text("\n  working\n");
    with_first_line(&mut r.h, "a.txt", "agents.send");
    r.wait_text("Attached: @a.txt#L1");
    r.show();
    r.api_prompt("first try");
    r.type_prompt("my draft");
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);

    r.api_prompt("/script cancel-ok");
    r.h.keys("M-p");
    assert!(r.text().ends_with("Attached: @a.txt#L1\n"));
    r.api_prompt("second try");
    r.wait_text("Queued: second try (attached: @a.txt");
    let doc = capture(&r.h);
    let thread = doc.buffers.iter().find(|b| b.kind == "agent").expect("thread");
    assert_eq!(thread.data["draft"], "my draft");
    let recovered = thread.data["recovered"].as_array().expect("unsent attachment");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0]["draft"], "");
    assert_eq!(recovered[0]["attached"].as_array().map(Vec::len), Some(1));
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
}

#[test]
fn cancelling_the_turn_restores_the_waiting_text_and_attachments() {
    let Some(mut r) = running_with("ok", &[("a.txt", "one\nmore\n"), ("b.txt", "two\nmore\n")]) else {
        return;
    };
    r.prompt("/script cancel-ok");
    r.wait_text("\n  working\n");
    assert!(!r.text().contains("Codex is working"));
    r.h.advance(Duration::from_secs(2));
    r.wait_text("Codex is working (");
    assert!(r.text().contains("C-c C-k to stop with an empty prompt)  2 s"));
    with_first_line(&mut r.h, "a.txt", "agents.send");
    r.prompt("first");
    assert!(r.text().contains("Queued: first"), "{}", r.text());
    with_first_line(&mut r.h, "b.txt", "agents.send");
    r.prompt("second");
    r.h.keys("C-c C-k");
    assert!(!r.text().contains("Queued:"), "{}", r.text());
    assert!(r.text().ends_with("first\n\nsecond"), "{}", r.text());
    wait(&mut r.h, "stopped", |h| {
        acp(h).is_some_and(|s| matches!(s.state, AgentState::Idle | AgentState::Done))
    });
    assert_eq!(r.prompts().len(), 1);
    r.h.advance(Duration::from_millis(500)).keys("C-c C-c");
    let sent = r.wait_prompts(2);
    assert_eq!(sent[1][0]["resource"]["text"], "one\n");
    assert_eq!(sent[1][1]["resource"]["text"], "two\n");
    assert_eq!(sent[1][2]["text"], "first\n\nsecond");
    r.wait_state(AgentState::Done);
    r.h.type_text("mine").keys("M-p");
    assert!(r.text().ends_with("\nfirst\n\nsecond"), "{}", r.text());
    run(&mut r.h, "composer.next");
    assert!(r.text().ends_with("\nmine"), "{}", r.text());
}

#[test]
fn recalling_a_prompt_from_a_permission_row_moves_return_to_the_prompt() {
    for scheme in ["emacs", "ned-adv360"] {
        let Some(mut r) = running() else { return };
        use_scheme(&mut r.h, scheme);
        r.show();
        r.prompt("follow up");
        r.wait_state(AgentState::Done);
        // API prompts leave the shared history alone.
        r.api_prompt("/script permission");
        r.wait_state(AgentState::Blocked);
        let row = r.text().find("Always allow").expect("permission option");
        point(&mut r.h, row);
        r.h.advance(Duration::from_millis(500)).keys("M-p RET");
        r.wait_text("Queued: follow up");
        assert_eq!(r.state(), AgentState::Blocked);
        assert!(r.chosen().is_empty());
        assert_eq!(r.prompts().len(), 2);
        r.h.keys("C-c C-d");
        r.wait_state(AgentState::Done);
        assert_eq!(r.chosen(), ["reject"]);
    }
}

#[test]
fn repeated_send_and_stop_keys_leave_returned_drafts_alone() {
    let Some(mut r) = running() else { return };
    r.prompt("original");
    r.wait_state(AgentState::Done);
    r.h.type_text("keep").keys("M-p C-c C-k C-c C-k");
    assert!(r.text().ends_with("\nkeep"));
    r.h.keys("<left> C-c C-k");
    assert!(r.text().ends_with('\n'));
    r.h.type_text("mine").keys("M-p RET RET");
    assert!(r.text().ends_with("\nmine"));
    r.h.type_text("!");
    assert!(r.text().ends_with("\nmine!"));
    r.wait_prompts(2);
    r.wait_state(AgentState::Done);
    assert_eq!(r.prompts().len(), 2);
    r.h.keys("C-c C-k");
    r.prompt("/script cancel-twice");
    r.wait_text("\n  working\n");
    r.prompt("waiting");
    r.h.keys("C-c C-k C-c C-k");
    r.wait_state(AgentState::Done);
    let cancels = recorded(&r.record)
        .into_iter()
        .filter(|m| m["method"] == "session/cancel")
        .count();
    assert_eq!(cancels, 2);
    r.h.type_text("!");
    assert!(r.text().ends_with("\nwaiting!"));
    r.h.keys("C-c C-k");

    r.prompt("/script cancel-ok");
    r.wait_prompts(4);
    r.prompt("keep queued");
    r.h.type_text("my draft").keys("M-p <home> C-k");
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    run(&mut r.h, "composer.next");
    assert!(r.text().ends_with("\nmy draft"));
    r.h.keys("M-p");
    assert!(r.text().ends_with("\nkeep queued"));
}

#[test]
fn the_stop_key_discards_a_draft_or_attachments_before_stopping() {
    let Some(mut r) = running_with("ok", &[("a.txt", "one\n")]) else {
        return;
    };
    r.prompt("/script cancel-ok");
    r.wait_text("\n  working\n");
    r.h.advance(Duration::from_secs(1));
    r.wait_text("C-c C-k to stop");
    r.h.type_text(" ");
    assert!(r.text().ends_with("\n "));
    r.h.keys("C-c C-k");
    assert!(r.text().ends_with("to stop with an empty prompt)  1 s\n"));
    assert_eq!(r.state(), AgentState::Working);

    with_first_line(&mut r.h, "a.txt", "agents.send");
    r.wait_text("Attached: @a.txt#L1");
    assert!(r.text().ends_with("Attached: @a.txt#L1\n"));
    r.h.keys("C-c C-k");
    let text = r.text();
    assert!(!text.contains("Attached:"), "{text}");
    assert!(text.contains("C-c C-k to stop"), "{text}");
    assert_eq!(r.state(), AgentState::Working);

    point(&mut r.h, 0);
    lua(&mut r.h, "ned.modal.enter('normal')");
    r.h.keys("C-c C-k");
    r.wait_state(AgentState::Done);
    let sent = recorded(&r.record);
    assert_eq!(sent.iter().filter(|m| m["method"] == "session/cancel").count(), 1);
}

#[test]
fn a_prompt_written_while_the_agent_starts_goes_out_when_it_is_ready() {
    let Some(mut h) = harness(&[]) else { return };
    let record = h.fixture().dir().join("record.jsonl");
    let args = [
        "--scenario",
        "slow-init",
        "--delay-ms",
        "1500",
        "--record",
        &record.to_string_lossy(),
    ];
    set_adapter(&mut h, &fake().expect("the fake"), &args);
    run(&mut h, "agents.new_here");
    answer_trust(&mut h, "y");
    wait(&mut h, "announced", |h| said(h, "Codex: starting"));
    h.type_text("early").keys("C-c C-c");
    let b = thread_of(&acp(&h).expect("a starting session"));
    let text = thread_text(&mut h, b);
    assert!(
        text.contains("Starting ") && text.contains("Queued: early"),
        "{text}"
    );
    wait_state(&mut h, AgentState::Done);
    let sent = recorded(&record);
    assert!(
        sent.iter()
            .any(|m| m["params"]["prompt"] == json!([{"type": "text", "text": "early"}]))
    );
}

#[test]
fn a_failed_turn_drops_the_queued_prompt_with_the_session() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    r.prompt("later");
    let id = r.session.id;
    r.h.update(|cx| hub::kill(cx, id)).expect("killed");
    wait(&mut r.h, "ended", |h| acp(h).is_none());
    let text = r.text();
    assert!(text.contains("Queued prompt not sent:"), "{text}");
    assert!(!text.contains("Queued: later"), "{text}");
    assert!(!text.contains("asks:"), "{text}");
    assert!(!text.contains("Failed:"), "{text}");
    assert!(text.contains("× notes.txt"), "{text}");
    r.h.type_text("more").keys("C-c C-c");
    assert!(said(&r.h, "The agent has ended"), "{}", r.h.buffer("Messages"));
}

fn with_first_line(h: &mut Harness, file: &str, command: &str) {
    open_file(h, file);
    select_region(h, 0, 4);
    run(h, command);
}

const PIXEL: &str = "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";

fn pixel() -> Vec<u8> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    STANDARD.decode(PIXEL).expect("one GIF pixel")
}

#[test]
fn pictures_are_snapshots_for_image_agents_and_links_for_the_rest() {
    for scenario in ["images", "links-only"] {
        let Some(mut r) = running_with(scenario, &[]) else {
            return;
        };
        std::fs::write(r.h.path("pixel.gif"), pixel()).unwrap();
        open_file(&mut r.h, "pixel.gif");
        run(&mut r.h, "agents.send");
        r.wait_text("Attached: @pixel.gif");
        r.show();
        r.h.keys("@").type_text("pixel.gif").keys("RET");
        r.wait_text("Attached: @pixel.gif, @pixel.gif");
        std::fs::write(r.h.path("pixel.gif"), b"changed").unwrap();
        r.prompt("");
        let prompts = r.wait_prompts(1);
        assert_eq!(prompts[0][0], prompts[0][1]);
        if scenario == "images" {
            assert_eq!(
                prompts[0][0],
                json!({"type":"image", "data":PIXEL, "mimeType":"image/gif"})
            );
        } else {
            assert_eq!(prompts[0][0]["type"], "resource_link");
        }
        assert_eq!(prompts[0].as_array().expect("prompt blocks").len(), 2);
        r.wait_state(AgentState::Done);
        let text = r.text();
        assert!(!text.contains(PIXEL));
        assert_eq!(text.contains("[Image]"), scenario == "images");
        assert!(!r.h.buffer("Messages").contains(PIXEL));
        let log = format!("{} ACP log", r.name());
        run(&mut r.h, "agents.acp_log");
        wait(&mut r.h, "the log", |h| h.buffer(&log).contains("session/prompt"));
        assert!(!r.h.buffer(&log).contains(PIXEL));
    }
}

fn paste_picture(r: &mut Running) -> PathBuf {
    use ned_display::{ClipError, ClipRequest, UiMsg, clipboard_channel};

    let (client, requests) = clipboard_channel();
    r.h.send(UiMsg::Clipboard(client)).settle();
    while requests.try_recv().is_some() {}
    let paste = |h: &mut Harness, text| {
        h.keys("C-y");
        let Some(ClipRequest::Read { reply, .. }) = requests.try_recv() else {
            panic!("text first")
        };
        reply.send(text).expect("clipboard text requested");
        h.settle();
    };
    paste(&mut r.h, Ok("look".to_owned()));
    assert!(r.text().ends_with("look"));
    paste(&mut r.h, Err(ClipError::Empty));
    let Some(ClipRequest::ReadImage { reply, .. }) = requests.try_recv() else {
        panic!("picture")
    };
    let id = r.session.id;
    let error =
        r.h.run("send during paste", move |core| async move {
            api::prompt(&core, id, "too early", None).await
        })
        .expect("prompt call finished")
        .expect_err("sending waits for the image");
    assert!(error.cmd().to_string().contains("attaching"));
    reply.send(Ok(pixel())).expect("clipboard image requested");
    r.wait_text("Attached: @clipboard.gif");
    let dir = r.h.update(|cx| {
        cx.editor()
            .state_dir()
            .expect("state directory")
            .join("agent-images")
    });
    let path = std::fs::read_dir(dir)
        .expect("agent images directory")
        .next()
        .expect("a pasted image")
        .expect("image entry")
        .path();
    assert_eq!(std::fs::read(&path).expect("pasted image"), pixel());
    path
}

#[test]
fn restored_clipboard_links_belong_to_the_restored_thread() {
    let Some(mut r) = running_with("load-replay", &[("notes.txt", "alpha\nbeta\n")]) else {
        return;
    };
    let old = paste_picture(&mut r);
    let doc = capture(&r.h);
    r.h.update(|cx| cx.editor().kill_buffer(r.thread));
    wait(&mut r.h, "removed the pasted file", |_| !old.exists());
    restore_doc(&mut r.h, &doc);
    let restored = wait_state(&mut r.h, AgentState::Idle);
    r.h.keys("C-c C-c");
    let sent = r.wait_prompts(1);
    let path = ned_platform::file_uri::to_path(sent[0][0]["uri"].as_str().unwrap()).unwrap();
    assert_ne!(path, old);
    assert_eq!(std::fs::read(&path).expect("restored clipboard image"), pixel());
    wait_state(&mut r.h, AgentState::Done);
    r.h.update(|cx| cx.editor().kill_buffer(thread_of(&restored)));
    wait(&mut r.h, "removed the restored image", |_| !path.exists());
}

#[test]
fn a_picture_only_paste_follows_the_draft_through_retry_and_the_thread_until_close() {
    for scenario in ["images", "load-replay"] {
        let Some(mut r) = running_with(scenario, &[("notes.txt", "alpha\nbeta\n")]) else {
            return;
        };
        let path = paste_picture(&mut r);
        if scenario == "load-replay" {
            let id = r.session.id;
            r.h.update(|cx| hub::kill(cx, id)).unwrap();
            wait(&mut r.h, "ended", |h| acp(h).is_none());
            let adapter = fake().unwrap();
            set_adapter(&mut r.h, &adapter, &[]);
            run(&mut r.h, "agents.acp_retry");
            r.wait_text("cannot open a saved session");
            assert!(path.exists());
            let args = ["--scenario", scenario, "--record", &r.record.to_string_lossy()];
            set_adapter(&mut r.h, &adapter, &args);
            run(&mut r.h, "agents.acp_retry");
            r.wait_state(AgentState::Idle);
            assert!(r.text().contains("Attached: @clipboard.gif"));
            assert!(r.text().contains("[Image]"));
            visit_from_thread(&mut r, "copy.txt", "notes.txt", 6);
            r.show();
        }
        r.prompt("");
        let prompts = r.wait_prompts(1);
        assert_eq!(prompts[0][1]["text"], "look");
        r.wait_state(AgentState::Done);
        if scenario == "images" {
            assert_eq!(prompts[0][0]["data"], PIXEL);
        } else {
            assert_eq!(
                prompts[0][0]["uri"],
                ned_platform::file_uri::from_path(&path).unwrap()
            );
            std::fs::write(r.h.path("clipboard.gif"), pixel()).unwrap();
            visit_from_thread(
                &mut r,
                "clipboard.gif",
                path.file_name().unwrap().to_str().unwrap(),
                0,
            );
        }
        assert!(path.exists());
        r.h.update(|cx| cx.editor().kill_buffer(r.thread));
        wait(&mut r.h, "removed the pasted file", |_| !path.exists());
    }
}

fn visit_from_thread(r: &mut Running, needle: &str, file: &str, byte: usize) {
    use ned_core::list::target::selected_window;
    use ned_core::view::ops;

    let source =
        r.h.update(|cx| selected_window(cx.editor()).expect("thread window"));
    let pos = r.text().find(needle).expect("row to visit");
    let first = needle.chars().next().expect("row text");
    point(&mut r.h, pos + first.len_utf8());
    r.h.keys("RET");
    wait(&mut r.h, needle, |h| {
        h.core()
            .read(|rdr| {
                let ed = rdr.editor();
                selected_window(ed).is_some_and(|view| {
                    let dest = &ed.views[view];
                    view != source
                        && ed.views[source].buffer == r.thread
                        && ed.buffers.by_name(file) == Some(dest.buffer)
                        && dest.sels.primary().head == byte
                })
            })
            .unwrap_or(false)
    });
    r.h.update(|cx| ops::select(cx.editor(), source).expect("back to the thread"));
}

#[test]
fn a_pending_edit_visits_the_old_text_without_answering() {
    let Some(mut r) = running_with("ok", &[("notes.txt", "alpha\nold\none\ntwo\n")]) else {
        return;
    };
    r.prompt("/script replacements");
    r.wait_text("Codex asks: Replace");
    r.wait_text("+second\n");
    for (row, byte) in [("-old", 6), ("+new", 6), ("+first", 10), ("+second", 14)] {
        visit_from_thread(&mut r, row, "notes.txt", byte);
    }
    assert_eq!(r.state(), AgentState::Blocked);
    let reject = r.text().find("Reject").expect("permission option");
    point(&mut r.h, reject);
    read_question(&mut r.h).keys("RET");
    r.wait_state(AgentState::Done);
    r.wait_text("You chose: Reject");
    run(&mut r.h, "fold.open_all");
    visit_from_thread(&mut r, "+second", "notes.txt", 14);
}

#[test]
fn a_tool_heading_keeps_its_filenames_and_explicit_fold_through_completion() {
    let Some(mut r) = running_with(
        "ok",
        &[
            ("notes.txt", "unrelated\n"),
            ("old notes.txt", "one\nrevised\n"),
            ("Makefile", "build\n"),
        ],
    ) else {
        return;
    };
    r.prompt("/script running-diff");
    r.wait_text("+revised\n");
    assert!(r.h.screen().contains("+revised"));
    run(&mut r.h, "fold.close_all");
    assert!(!r.h.screen().contains("+revised"));
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    r.wait_text("✓ old notes.txt, Makefile  +2 -2");
    assert!(!r.h.screen().contains("+revised"));
    visit_from_thread(&mut r, "notes.txt, Makefile", "old notes.txt", 4);
    visit_from_thread(&mut r, "Makefile  +2", "Makefile", 0);
    run(&mut r.h, "fold.open_all");
    assert!(r.h.screen().contains("+revised"));
}

#[test]
fn return_visits_the_edit_or_link_in_another_window() {
    let Some(mut r) = running_with(
        "ok",
        &[
            ("notes.txt", "alpha\none\ntwo\n"),
            ("old notes.txt", "one\ntwo\n"),
            ("other.txt", "twice\ntwice\n"),
            ("paired.txt", "first\nlast\nlast\n"),
            ("full.txt", "top\nafter\nend\n"),
        ],
    ) else {
        return;
    };
    r.prompt("/script snippets");
    r.wait_state(AgentState::Done);
    r.wait_text("+last");
    r.wait_text("label.txt");
    r.wait_text("notes.txt, other.txt, paired.txt");
    for (needle, file, byte) in [
        ("✓ notes.txt", "notes.txt", 6),
        ("+two", "notes.txt", 10),
        ("+twice", "other.txt", 0),
        ("+alpha", "notes.txt", 0),
        ("+last", "paired.txt", 11),
        ("Read the file", "notes.txt", 10),
        ("notes or other.txt", "notes.txt", 11),
        ("other.txt:2", "other.txt", 6),
        ("label.txt", "notes.txt", 6),
    ] {
        visit_from_thread(&mut r, needle, file, byte);
        if needle == "✓ notes.txt" {
            r.h.keys("TAB");
            assert!(r.h.screen().contains("+two"));
        }
    }
    r.insert_in_scratch("See [notes](notes.txt#L3C2) or other.txt:2\n[label.txt](<notes.txt#L2>)");
    r.show();
    r.prompt("/script locations");
    r.wait_text("+after");
    r.wait_text("other.txt:2:3: second");
    run(&mut r.h, "fold.open_all");
    visit_from_thread(&mut r, "notes.txt from disk", "old notes.txt", 4);
    visit_from_thread(&mut r, "+after", "full.txt", 4);
    visit_from_thread(&mut r, "other.txt'", "other.txt", 6);
    visit_from_thread(&mut r, "other.txt:2:3: second", "other.txt", 8);
}

#[test]
fn a_read_only_draft_keeps_its_text_and_attachments_on_send_and_cancel() {
    let Some(mut r) = running_with("ok", &[("a.txt", "one\ntwo\n")]) else {
        return;
    };
    with_first_line(&mut r.h, "a.txt", "agents.send");
    r.wait_text("Attached: @a.txt#L1");
    r.show();
    r.h.type_text("explain");
    run(&mut r.h, "buffer.read_only_toggle");
    let before = r.text();
    for command in ["composer.send", "composer.cancel"] {
        run(&mut r.h, command);
        assert_eq!(r.text(), before);
    }
    run(&mut r.h, "buffer.read_only_toggle");
    run(&mut r.h, "composer.send");
    r.wait_state(AgentState::Done);
    let prompts = r.prompts();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0][0]["resource"]["text"], "one\n");
}

#[test]
fn what_agents_send_attaches_goes_with_the_next_prompt() {
    for (scenario, embedded) in [("ok", true), ("links-only", false)] {
        let Some(mut r) = running_with(scenario, &[("a.txt", "one\ntwo\n")]) else {
            return;
        };
        with_first_line(&mut r.h, "a.txt", "agents.send");
        r.wait_text("Attached: @a.txt#L1");
        r.show();
        r.prompt("why?");
        let sent = r.wait_prompts(1);
        let blocks = sent[0].as_array().expect("blocks");
        assert_eq!(blocks.last(), Some(&json!({"type": "text", "text": "why?"})));
        if embedded {
            assert_eq!(blocks.len(), 2, "{blocks:?}");
            assert_eq!(blocks[0]["resource"]["text"], "one\n");
        } else {
            assert_eq!(blocks[0]["type"], "resource_link", "{blocks:?}");
            assert_eq!(blocks[1]["text"], "From a.txt:1:\n```\none\n```\n");
        }
        assert!(!r.text().contains("Attached:"), "{}", r.text());
        r.wait_state(AgentState::Done);
        assert!(r.text().contains("@a.txt#L1\n"), "{}", r.text());
        with_first_line(&mut r.h, "a.txt", "agents.send");
        r.show();
        r.h.keys("M-p C-c C-c");
        assert_eq!(r.wait_prompts(2)[1], sent[0]);
        assert!(!r.text().contains("Attached:"), "{}", r.text());
        r.wait_state(AgentState::Done);
        with_first_line(&mut r.h, "a.txt", "agents.send");
        r.wait_text("Attached: @a.txt#L1");
        r.show();
        r.h.keys("C-c C-k");
        assert!(!r.text().contains("Attached:"), "{}", r.text());
    }
}

#[test]
fn a_send_while_working_attaches_at_once_and_goes_with_the_next_prompt() {
    let Some(mut r) = running_with("ok", &[("a.txt", "one\ntwo\n")]) else {
        return;
    };
    r.prompt("/script ignore-cancel");
    // Cancellation ends the current anonymous message, so wait for its first chunk.
    r.wait_text("\n  working\n");
    with_first_line(&mut r.h, "a.txt", "agents.send");
    r.wait_text("Attached: @a.txt#L1");
    assert_eq!(r.state(), AgentState::Working);
    assert_eq!(r.prompts().len(), 1);
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    r.insert_in_scratch("working\n\n still going and done");
    r.show();
    r.prompt("explain");
    let prompts = r.wait_prompts(2);
    assert_eq!(prompts[1][0]["resource"]["text"], "one\n");
    assert_eq!(prompts[1][1]["text"], "explain");
    assert!(!r.text().contains("Attached:"));
}

#[test]
fn a_queued_prompt_keeps_its_file_unsaved_buffer_and_diagnostics() {
    let Some(mut r) = running_with("ok", &[("a.txt", "one\n")]) else {
        return;
    };
    r.prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    open_file(&mut r.h, "a.txt");
    run(&mut r.h, "agents.send");
    r.wait_text("Attached: @a.txt");
    run(&mut r.h, "live.back");
    point(&mut r.h, 0);
    r.h.type_text("edited ");
    run(&mut r.h, "agents.send");
    run(&mut r.h, "live.back");
    lua(
        &mut r.h,
        r#"
        ned.option.set("lsp.diagnostics", true)
        ned.lsp.diagnostics.set(ned.buffer.current(), "lint", {
            { start = 0, ["end"] = 1, severity = "warning", message = "unused" }
        })
    "#,
    );
    run(&mut r.h, "agents.send_diagnostics");
    r.wait_text("1 diagnostic");
    r.prompt("check");
    r.wait_text("Queued: check (attached: @a.txt");
    read_question(&mut r.h).keys("C-c C-y");
    let prompts = r.wait_prompts(2);
    let blocks = &prompts[1];
    assert_eq!(blocks[0]["type"], "resource_link");
    assert_eq!(blocks[1]["resource"]["text"], "edited one\n");
    assert_eq!(
        blocks[2]["text"],
        "Diagnostics (lint):\na.txt:1:1: warning: unused\n"
    );
    assert_eq!(blocks[3]["text"], "check");
}

#[test]
fn insert_and_live_copy_use_the_same_turn_and_status_updates_keep_its_title() {
    let Some(mut r) = running() else { return };
    r.prompt("/script text");
    r.wait_state(AgentState::Done);
    r.prompt("/script reply");
    r.wait_state(AgentState::Done);
    let expected = "\tChanged café.\\u{1b}[2J  \n";
    r.insert_in_scratch(expected);

    let state =
        r.h.update(|cx| ned_core::buffer::state::buffer_state(cx.editor(), r.thread));
    let state = state.expect("switcher state");
    assert_eq!(state.task.as_deref(), Some("Fix notes"));
    assert_eq!(state.label, "done");
    run(&mut r.h, "live.side_focus");
    run(&mut r.h, "live.next_group");
    r.h.settle();
    run(&mut r.h, "live.copy_output");
    wait(&mut r.h, "copied", |h| said(h, "Copied output from"));
    let copied =
        r.h.update(|cx| cx.editor().kill.current().map(|entry| entry.joined()));
    assert_eq!(copied.as_deref(), Some(expected));
    run(&mut r.h, "agents.list");
    wait(&mut r.h, "the session title", |h| {
        h.buffer("agents").contains("Fix notes")
    });
}

#[test]
fn insert_reply_keeps_only_messages_after_the_last_call_and_separates_them() {
    let Some(mut r) = running() else { return };
    r.prompt("/script tool");
    r.wait_state(AgentState::Done);
    r.prompt("/script final");
    r.wait_state(AgentState::Done);
    r.insert_in_scratch("Updated notes.txt.\n\nChecks passed.");
}

#[test]
fn interrupted_answers_stay_in_the_thread_and_out_of_insert_reply() {
    for (script, partial) in [("cancel-ok", "working"), ("exit-mid-prompt", "partial")] {
        let Some(mut r) = running() else { return };
        r.prompt(&format!("/script {script}"));
        r.wait_text(&format!("\n  {partial}\n"));
        if script == "cancel-ok" {
            run(&mut r.h, "agents.cancel");
            r.wait_state(AgentState::Done);
        } else {
            r.wait_state(AgentState::Error);
            assert!(r.text().contains("× Edit (t1)"));
        }
        lua(
            &mut r.h,
            "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
        );
        let before = r.h.buffer("scratch");
        run(&mut r.h, "agents.insert_reply");
        wait(&mut r.h, "no complete reply", |h| {
            said(h, "The agent has no reply yet")
        });
        assert_eq!(r.h.buffer("scratch"), before);
        assert!(r.text().contains(partial));
    }
}

#[test]
fn insert_keeps_anonymous_text_and_the_whole_last_chunk() {
    let Some(mut r) = running() else { return };
    r.prompt("/script no-ids");
    r.wait_state(AgentState::Done);
    r.insert_in_scratch("one two\n\nthree");
    r.show();
    r.prompt("/script last-chunk-offload");
    r.wait_state(AgentState::Done);
    r.insert_in_scratch(&format!("one two\n\nthreestart {}", "x".repeat(200 << 10)));
}

#[test]
fn review_still_includes_changes_before_the_queued_prompt() {
    let Some(mut h) = harness(&[]) else { return };
    let project = h.fixture();
    project.write("notes.txt", "before\n").expect("notes");
    ned_app::headless::ext::git::fixture_step(&h, project.dir(), &["init", "-q"]).expect("repository");
    let session = start(&mut h);
    h.type_text("/script permission").keys("C-c C-c");
    wait_state(&mut h, AgentState::Blocked);
    assert_eq!(acp(&h).expect("session").checkpoints.len(), 1);
    h.type_text("check \"notes\"").keys("C-c C-c");
    h.fixture()
        .write("notes.txt", "first edit\n")
        .expect("agent edit");
    read_question(&mut h).keys("C-c C-y");
    wait_state(&mut h, AgentState::Done);
    assert_eq!(acp(&h).expect("session").checkpoints.len(), 2);
    h.fixture()
        .write("notes.txt", "second edit\n")
        .expect("agent edit");
    let review = h.update(|cx| format!("review: {}", session.name(cx.editor())));
    run(&mut h, "agents.review");
    wait(&mut h, "the change", |h| h.screen().contains("second edit"));
    wait(&mut h, "the checkpoint title", |h| {
        h.buffer(&review).contains("/script permission")
    });
    let diff = h.buffer(&review);
    assert!(
        diff.contains("before") && diff.contains("second edit") && !diff.contains("first edit"),
        "{diff}"
    );
}

#[test]
fn sending_a_selection_starts_the_configured_conversation_and_back_returns_to_code() {
    let opts = HarnessOpts {
        files: vec![("a.txt".to_owned(), "one\ntwo\n".to_owned())],
        ..HarnessOpts::default()
    };
    let Some(mut h) = harness_with(&[], opts) else {
        return;
    };
    with_first_line(&mut h, "a.txt", "agents.send");
    answer_trust(&mut h, "y");
    let b = thread_of(&wait_state(&mut h, AgentState::Idle));
    assert!(thread_text(&mut h, b).contains("Attached: @a.txt#L1"));
    run(&mut h, "live.back");
    assert_eq!(
        lua(&mut h, "return ned.buffer.current().name == 'a.txt'"),
        ned_core::Value::Bool(true)
    );
}

#[test]
fn back_from_a_second_conversation_restores_the_file_selection() {
    back_from_second_agent(false);
}

#[test]
#[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
fn back_from_a_terminal_started_in_a_conversation_restores_the_file_selection() {
    back_from_second_agent(true);
}

fn back_from_second_agent(terminal: bool) {
    let opts = HarnessOpts {
        files: vec![("a.txt".to_owned(), "one\ntwo\n".to_owned())],
        ..HarnessOpts::default()
    };
    let Some(mut h) = harness_with(&[], opts) else {
        return;
    };
    with_first_line(&mut h, "a.txt", "agents.new_here");
    answer_trust(&mut h, "y");
    let first = wait_state(&mut h, AgentState::Idle);
    assert!(thread_text(&mut h, thread_of(&first)).contains("Attached: @a.txt#L1"));
    if terminal {
        let program = quoted(&fake().expect("program").to_string_lossy());
        lua(
            &mut h,
            &format!("ned.opt.agents.use_acp = {{}}; ned.opt.agents.executables = {{ codex = {program} }}"),
        );
    }
    run(&mut h, "agents.new_here");
    wait(&mut h, "the second agent in the file window", |h| {
        h.core()
            .read(|r| {
                let ed = r.editor();
                let view = ned_core::list::target::selected_window(ed)?;
                let b = ed.views.get(view)?.buffer;
                hub::sessions(ed)
                    .into_iter()
                    .find(|s| s.id != first.id && s.surface.buffer() == Some(b))
            })
            .expect("read")
            .is_some_and(|s| matches!(s.surface, ned_agents::session::Surface::Terminal(_)) == terminal)
    });
    run(&mut h, "live.back");
    h.update(|cx| {
        let ed = cx.editor();
        let view = ned_core::list::target::selected_window(ed).expect("file window");
        let b = ned_core::view::flushed_buffer_of(ed, view).expect("file");
        assert_eq!(ed.buffers.by_name("a.txt"), Some(b));
        let sels = &ed.views[view].sels;
        assert_eq!(
            ned_core::select::ops::active_region(sels, sels.primary()),
            Some(0..4)
        );
    });
}

#[test]
fn a_mention_finds_a_nested_file_by_name_and_quitting_keeps_the_at_sign() {
    let Some(mut r) = running_with("ok", &[(".project", ""), ("src/acp/render.rs", "")]) else {
        return;
    };
    r.h.type_text("see @render");
    wait(&mut r.h, "the nested file", |h| h.screen().contains("render.rs"));
    r.h.keys("RET");
    r.wait_text("render.rs ");
    r.h.keys("@");
    wait(&mut r.h, "the file picker", |h| {
        h.screen().contains("Mention file")
    });
    r.h.keys("C-g");
    r.wait_text("render.rs @");
    assert!(r.text().replace('\\', "/").ends_with("see @src/acp/render.rs @"));
}

#[test]
fn a_mention_tracks_a_reply_but_cancels_if_the_cursor_moves() {
    let Some(mut r) = running_with("ok", &[(".project", ""), ("notes.txt", "")]) else {
        return;
    };
    r.type_prompt("see this");
    lua(
        &mut r.h,
        "draft = ned.view.current(); draft:set_selections({ draft.buffer:len() - 4 })",
    );
    r.h.keys("@").type_text("notes");
    wait(&mut r.h, "the file picker", |h| h.screen().contains("notes.txt"));
    r.api_prompt("earlier");
    r.wait_state(AgentState::Done);
    r.h.keys("RET");
    r.wait_text("see @notes.txt this");

    r.h.keys("@").type_text("notes");
    wait(&mut r.h, "the file picker", |h| {
        h.screen().contains("Mention file")
    });
    lua(&mut r.h, "draft:set_selections({ draft.buffer:len() })");
    r.h.keys("RET");
    wait(&mut r.h, "the picker to close", |h| {
        !h.screen().contains("Mention file")
    });
    assert!(r.text().ends_with("see @notes.txt this"));
}

#[test]
fn output_during_the_picker_keeps_the_new_agent_visible_and_its_checkpoints_separate() {
    use ned_agents::review::checkpoint::session_key;

    let Some(mut h) = harness(&[]) else { return };
    let first = start(&mut h);
    assert!(first.native_id.is_some());
    lua(&mut h, "ned.opt.agents.choose = true");
    h.type_text("next");
    let end = thread_text(&mut h, thread_of(&first)).len();
    lua(
        &mut h,
        &format!(
            "ned.window.current():set_selections({{ {{ mark = {}, head = {end} }} }}, {{ region = 'active' }})",
            end - 4
        ),
    );
    run(&mut h, "agents.new_here");
    wait(&mut h, "agent picker", |h| h.screen().contains("Agent ("));
    let id = first.id;
    h.run("prompt", move |core| async move {
        api::prompt(&core, id, "hello", None).await.expect("sent")
    });
    wait_state(&mut h, AgentState::Done);
    h.type_text("codex").keys("RET");
    wait(&mut h, "second adapter", |h| {
        h.core()
            .read(|r| {
                hub::sessions(r.editor())
                    .iter()
                    .any(|s| s.id != id && s.state == AgentState::Idle)
            })
            .expect("sessions")
    });
    let thread = h.update(|cx| {
        let ed = cx.editor();
        let view = ned_core::list::target::selected_window(ed).expect("new window");
        let thread = ed.views[view].buffer;
        let second = hub::session_in(ed, thread).expect("visible agent");
        assert_ne!(second, id);
        assert_eq!(
            hub::session(ed, second).expect("second agent").native_id,
            first.native_id
        );
        let key = session_key(ed, id).expect("first key");
        assert_ne!(Some(&key), first.native_id.as_ref());
        assert_ne!(key, session_key(ed, second).expect("second key"));
        thread
    });
    assert!(thread_text(&mut h, thread).contains("Attached:"));
}

#[test]
fn asking_in_another_frame_accepts_typing_before_and_after_focus_arrives() {
    use ned_core::{server, view::ops};
    use ned_display::{InputEvent, UiMsg};

    let Some(mut r) = running_with("ok", &[("a.txt", "one\ntwo\n")]) else {
        return;
    };
    let b = r.thread;
    let (other, target) = r.h.update(|cx| {
        let here = cx.editor().focused_frame().expect("first frame");
        let other = server::open_new_frame(cx, server::Frontend::Gui, Some(b)).expect("second frame");
        let target = ops::selected(cx.editor(), other).expect("thread window");
        assert!(server::focus_frame(cx.editor(), here));
        (other, target)
    });
    with_first_line(&mut r.h, "a.txt", "agents.ask");
    let end = r.text().len();
    assert_eq!(
        r.h.update(|cx| cx.editor().views[target].sels.primary().head),
        end
    );
    r.h.type_text("why");
    assert!(r.text().ends_with("\n> one\n\nwhy"));
    r.h.send(UiMsg::Input(InputEvent::Focus {
        frame: other,
        focused: true,
    }));
    r.h.type_text("?");
    assert!(r.text().ends_with("\n> one\n\nwhy?"));
    assert_eq!(r.h.buffer("a.txt"), "one\ntwo\n");
}

#[test]
fn a_region_goes_with_the_first_prompt_of_a_new_agent_and_agents_ask_quotes_one() {
    let opts = HarnessOpts {
        files: vec![("a.txt".to_owned(), "one\ntwo\n".to_owned())],
        ..HarnessOpts::default()
    };
    let Some(mut h) = harness_with(&[], opts) else {
        return;
    };
    with_first_line(&mut h, "a.txt", "agents.new_here");
    answer_trust(&mut h, "y");
    let session = wait_state(&mut h, AgentState::Idle);
    let b = thread_of(&session);
    let text = thread_text(&mut h, b);
    assert!(text.ends_with("\nAttached: @a.txt#L1\n"), "{text}");
    run(&mut h, "live.back");
    assert_eq!(
        lua(&mut h, "return ned.buffer.current().name").as_str(),
        Some("a.txt")
    );
    with_first_line(&mut h, "a.txt", "agents.ask");
    h.type_text("why?");
    let text = thread_text(&mut h, b);
    assert!(text.ends_with("\n> one\n\nwhy?"), "{text}");
    run(&mut h, "live.back");
    assert_eq!(
        lua(&mut h, "return ned.buffer.current().name").as_str(),
        Some("a.txt")
    );
    with_first_line(&mut h, "a.txt", "agents.ask");
    assert!(thread_text(&mut h, b).ends_with("why?\n> one\n\n"));
}

fn assert_option(r: &mut Running, label: &str) {
    let b = r.thread;
    r.h.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let frame = ed.focused_frame().expect("frame");
        let view = &ed.views[ed.focused_view(frame).expect("view")];
        assert_eq!(view.buffer, b);
        let text = ed.buffers.get(b).expect("thread").text();
        let line = text.line_range(text.line_of(view.sels.primary().head));
        let row = text.slice(line).to_string();
        assert!(row.ends_with(label), "expected {label:?} on {row:?}");
    });
}

#[test]
fn a_permission_visit_positions_both_frames_before_a_raise_can_be_ignored() {
    use ned_core::server;
    use ned_display::{InputEvent, UiMsg};

    let Some(mut r) = running() else { return };
    r.prompt("/script permission");
    r.wait_text("+new\n");
    r.h.type_text("unfinished draft");
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    let b = r.thread;
    let other = r.h.update(|cx| {
        let here = cx.editor().focused_frame().expect("first frame");
        let other = server::open_new_frame(cx, server::Frontend::Gui, Some(b)).expect("second frame");
        assert!(server::focus_frame(cx.editor(), here));
        other
    });
    r.h.send(UiMsg::Resize {
        frame: other,
        size_px: (100 * 8, 24 * 20),
        scale: 1.0,
    });
    answer_permission(&mut r.h, "agents.deny");
    assert_option(&mut r, "Reject");
    r.h.advance(Duration::from_millis(350)).keys("RET");
    assert_option(&mut r, "Reject");
    assert!(r.text().ends_with("unfinished draft"));
    read_question(&mut r.h).send(UiMsg::Input(InputEvent::Focus {
        frame: other,
        focused: true,
    }));
    r.h.keys("RET");
    assert_option(&mut r, "Reject");
    assert!(r.chosen().is_empty());
    read_question(&mut r.h).keys("RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["reject"]);
    assert_eq!(r.prompts().len(), 1);
    assert!(r.text().ends_with("unfinished draft"));
}

#[test]
fn a_narrow_split_wraps_the_selected_option_in_full() {
    let Some(mut r) = running() else { return };
    let frame = r.h.update(|cx| cx.editor().focused_frame()).expect("frame");
    r.h.send(ned_display::UiMsg::Resize {
        frame,
        size_px: (80 * 8, 24 * 20),
        scale: 1.0,
    });
    run(&mut r.h, "window.split_right");
    for (label, key, choice) in [
        ("No, and tell Codex what to do differently", "C-c C-d", "cancel"),
        ("Yes, and don't ask again", "RET", "accept_execpolicy_amendment"),
    ] {
        r.prompt("/script codex-permission");
        r.wait_text("Codex asks:");
        let at = r.text().rfind(label).expect("option");
        point(&mut r.h, at);
        read_question(&mut r.h).keys(key);
        r.wait_state(AgentState::Done);
        assert_eq!(r.chosen().last().map(String::as_str), Some(choice));
    }
}

#[test]
fn a_key_picks_the_only_option_of_its_kind_and_the_echo_names_it() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    let session = acp(&r.h).expect("the session");
    assert_eq!(session.wait_for, Some(WaitFor::Permission));
    assert_eq!(session.reason.as_deref(), Some("Edit (t1)"));
    let text = r.text();
    for line in [
        "Codex asks: Edit (t1)\n",
        "\n  C-c C-y  Allow\n",
        "\n  C-c C-a  Always allow\n",
        "\n  C-c C-d  Reject\n",
        "\n  Never allow\n",
    ] {
        assert!(text.contains(line), "{line:?} in {text}");
    }
    assert!(!text.contains("picks the option"), "{text}");
    read_question(&mut r.h).keys("C-c C-a");
    assert!(said(&r.h, "codex: Always allow"), "{}", r.h.buffer("Messages"));
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["always"]);
    assert!(r.text().contains("You chose: Always allow"), "{}", r.text());
    assert!(!r.text().contains("asks:"), "{}", r.text());

    // Permanent denial requires an explicit choice on its own row.
    r.prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    answer_permission(&mut r.h, "agents.answer");
    assert_option(&mut r, "Allow");
    r.h.keys("<down> <down> <down>");
    assert_option(&mut r, "Never allow");
    read_question(&mut r.h).keys("RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["always", "never"]);
    assert!(said(&r.h, "codex: Never allow"), "{}", r.h.buffer("Messages"));
}

#[test]
fn denying_from_another_buffer_reports_a_cancellation() {
    let Some(mut r) = running() else { return };
    r.prompt("/script codex-permission");
    r.wait_state(AgentState::Blocked);
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    answer_permission(&mut r.h, "agents.deny");
    assert_eq!(r.state(), AgentState::Blocked);
    assert!(r.h.screen().contains("Codex asks:"));
    assert_option(&mut r, "No, and tell Codex what to do differently");
    r.h.keys("C-c C-d");
    assert_eq!(r.state(), AgentState::Blocked);
    assert!(said(&r.h, "New question:"));
    let frame = r.h.update(|cx| cx.editor().focused_frame()).expect("frame");
    r.h.send(ned_display::UiMsg::Resize {
        frame,
        size_px: (300 * 8, 24 * 20),
        scale: 1.0,
    });
    run(&mut r.h, "window.split_right");
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    answer_permission(&mut r.h, "agents.deny");
    r.wait_state(AgentState::Done);
    let state =
        r.h.update(|cx| ned_core::buffer::state::buffer_state(cx.editor(), r.thread));
    assert_eq!(state.expect("switcher state").label, "cancelled");
    assert!(said(&r.h, "codex cancelled"), "{}", r.h.buffer("Messages"));
    assert!(!said(&r.h, "codex finished"));
}

#[test]
fn denying_a_codex_command_selects_cancel_and_the_next_prompt_works() {
    let Some(mut r) = running_with("options", &[]) else {
        return;
    };
    r.prompt("/script codex-permission");
    r.wait_text("Codex asks: printf 'hi' > notes.txt");
    let text = r.text();
    assert!(text.contains("● printf 'hi' > notes.txt"), "{text}");
    assert!(text.contains("\n  C-c C-y  Yes, proceed\n"), "{text}");
    assert!(text.contains("\n  C-c C-a  Yes, and don't ask again"), "{text}");
    assert!(
        text.contains("\n  C-c C-d  No, and tell Codex what to do differently"),
        "{text}"
    );
    r.prompt("apply the rest");
    r.wait_text("Queued: apply the rest");
    run(&mut r.h, "agents.next_mode");
    assert!(said(&r.h, "Wait for the turn to end before changing settings"));
    assert_eq!(r.state(), AgentState::Blocked);
    read_question(&mut r.h).keys("C-c C-d");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["cancel"]);
    assert_eq!(r.prompts().len(), 1);
    assert!(r.text().contains("Queued prompt not sent:"));
    assert_eq!(
        acp(&r.h).expect("the session").reason.as_deref(),
        Some("cancelled")
    );
    let text = r.text();
    assert!(
        text.contains("You chose: No, and tell Codex what to do differently"),
        "{text}"
    );
    assert!(!text.contains("asks:"), "{text}");
    assert!(
        !recorded(&r.record)
            .iter()
            .any(|m| m["method"] == "session/set_config_option")
    );
    run(&mut r.h, "agents.next_mode");
    r.wait_text("· Code");
    r.prompt("/script codex-permission");
    r.wait_state(AgentState::Blocked);
    read_question(&mut r.h).keys("C-c C-y");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["cancel", "allow_once"]);
    assert!(r.text().contains("You chose: Yes, proceed"), "{}", r.text());
}

#[test]
fn a_multiline_command_keeps_its_heading_and_opens_above_its_output() {
    let Some(mut r) = running() else { return };
    let command = "python3 - <<'PY'\nprint('command', 'output')\nPY";
    let title = "python3 - <<'PY' …";
    r.prompt(&format!("/script codex-permission {command}"));
    r.wait_state(AgentState::Blocked);
    assert_eq!(acp(&r.h).expect("the session").reason.as_deref(), Some(title));
    assert!(r.text().contains(&format!("● {title}\n")));
    read_question(&mut r.h).keys("C-c C-y");
    r.wait_state(AgentState::Done);
    let text = r.text();
    let step = format!("✓ {title}\n{command}\ncommand output\n");
    assert!(!text.contains("\\u{a}"), "{text}");
    let at = text.find(&step).expect("the heading, command and output");
    point(&mut r.h, at);
    assert!(!r.h.screen().contains("command output"));
    r.h.keys("TAB");
    assert!(r.h.screen().contains("command output"), "{}", r.h.screen());
}

#[test]
fn a_script_shows_its_lines_and_directory_before_the_tabbed_diff() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission-script");
    let heading = "Codex asks: cat > Makefile <<'EOF'";
    r.wait_text(heading);
    r.wait_text("+\tnew\n");
    let text = r.text();
    let question = &text[text.find(heading).expect("the question")..];
    assert!(
        question.contains("\n    all:\n    \t@echo hi\\u{1b}\n    EOF\nin "),
        "{text}"
    );
    assert!(question.contains("/other\n"), "{text}");
    assert!(question.contains("-\told\n+\tnew\n"), "{text}");
    let reason = acp(&r.h).expect("the session").reason.expect("the command");
    assert!(
        reason.starts_with("in ") && reason.ends_with("/other: cat > Makefile <<'EOF' …"),
        "{reason}"
    );
    read_question(&mut r.h).keys("C-c C-d");
    r.wait_state(AgentState::Done);
}

#[test]
fn a_clipped_list_row_and_a_standing_grant_lead_to_the_option() {
    let Some(mut r) = running() else { return };
    r.prompt("/script codex-permission printf 'a long command that will not fit in the task column' && pwd");
    r.wait_text("Codex asks:");
    run(&mut r.h, "agents.list");
    wait(&mut r.h, "the clipped command", |h| {
        h.buffer("agents").contains('…')
    });
    read_question(&mut r.h).keys("y");
    assert_option(&mut r, "Yes, proceed");
    assert_eq!(r.state(), AgentState::Blocked);
    run(&mut r.h, "agents.list");
    read_question(&mut r.h).keys("Y");
    assert_option(&mut r, "commands that start with `printf`");
    assert!(r.chosen().is_empty());
    read_question(&mut r.h).keys("RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["accept_execpolicy_amendment"]);

    // A short command fits in the list. Denying once leaves that list selected.
    r.api_prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    run(&mut r.h, "agents.list");
    wait(&mut r.h, "the full task", |h| {
        h.buffer("agents").contains("Edit (t1)")
    });
    read_question(&mut r.h).keys("n");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["accept_execpolicy_amendment", "reject"]);
    assert_eq!(
        lua(&mut r.h, "return ned.buffer.current().name").as_str(),
        Some("agents")
    );
}

#[test]
fn up_from_an_empty_prompt_reaches_the_options_until_the_question_is_answered() {
    let Some(mut r) = running_with("options", &[]) else {
        return;
    };
    r.prompt("/script codex-permission");
    r.wait_text("No, and tell Codex what to do differently");
    read_question(&mut r.h).keys("<up> RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["cancel"]);
    r.h.keys("<up>");
    assert!(r.text().ends_with("\n/script codex-permission"));
}

fn with_live_panel() -> Option<Running> {
    let mut r = running()?;
    let frame = r.h.update(|cx| cx.editor().focused_frame()).expect("frame");
    r.h.send(ned_display::UiMsg::Resize {
        frame,
        size_px: (160 * 8, 32 * 20),
        scale: 1.0,
    });
    // The dot only appears when ned classifies the agent as waiting.
    lua(
        &mut r.h,
        "ned.opt.side.width = 46; ned.opt.modeline.agent_states = { 'waiting' }",
    );
    run(&mut r.h, "live.side_focus");
    run(&mut r.h, "live.side_focus");
    Some(r)
}

fn check_indicators(r: &mut Running, state: &str) {
    let name = r.name();
    let label = format!("Codex {state}");
    wait(&mut r.h, &format!("{state} in Live"), |h| {
        h.screen()
            .lines()
            .any(|row| row.contains(&name) && !row.contains(&label) && row.trim_end().ends_with(state))
    });
    let bar = lua(&mut r.h, "return ned.modeline.format()");
    let bar = bar.as_str().expect("the thread's mode line");
    assert!(bar.contains(&label), "{bar}");
    assert_eq!(bar.contains('●'), state == "waiting", "{bar}");
}

#[test]
fn a_late_codex_permission_changes_live_and_the_mode_line_to_waiting() {
    let Some(mut r) = with_live_panel() else { return };
    let marker = r.h.path("ask");
    r.prompt(&format!(
        "/script codex-permission-after-work {}",
        marker.display()
    ));
    r.wait_text("Checking the project.");
    check_indicators(&mut r, "working");
    std::fs::write(marker, "").expect("let the adapter ask");
    r.wait_state(AgentState::Blocked);
    assert_eq!(acp(&r.h).expect("session").wait_for, Some(WaitFor::Permission));
    check_indicators(&mut r, "waiting");
    r.h.advance(Duration::from_secs(2));
    check_indicators(&mut r, "waiting");
    r.h.keys("<up> RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["cancel"]);
}

#[test]
fn codex_form_answers_use_the_cursor_and_reach_the_agent_with_their_original_types() {
    for (script, keys, value) in [
        ("elicit", "<up> <up>", json!("Yes")),
        ("elicit-boolean", "<up>", json!(false)),
        ("elicit-async", "<up> <up> <up>", json!("Yes")),
    ] {
        let Some(mut r) = with_live_panel() else { return };
        r.prompt(&format!("/script {script}"));
        r.wait_text("Include examples?");
        r.wait_state(AgentState::Blocked);
        assert_eq!(acp(&r.h).expect("session").wait_for, Some(WaitFor::Input));
        check_indicators(&mut r, "waiting");
        r.h.keys(keys);
        assert!(r.answers().is_empty(), "moving the cursor sent an answer");
        read_question(&mut r.h).keys("RET");
        r.wait_state(AgentState::Done);
        let answers = r.answers();
        assert_eq!(answers.len(), 1, "{answers:?}");
        let result = &answers[0]["result"];
        assert_eq!(result["action"], "accept");
        assert_eq!(result["content"], json!({"question_0": value}));
        assert_eq!(r.prompts().len(), 1, "the answer is not a new chat turn");
    }
}

#[test]
fn queuing_a_follow_up_in_another_window_keeps_the_selected_answer() {
    let Some(mut r) = running() else { return };
    r.prompt("/script elicit");
    r.wait_state(AgentState::Blocked);
    r.wait_text("Include examples?");
    read_question(&mut r.h).keys("<up> <up>");
    assert_option(&mut r, "Yes");

    lua(
        &mut r.h,
        "first = ned.view.current()
         local other = first:split('below')
         other:select()
         other:set_selections({other.buffer:len()})",
    );
    r.prompt("続き\nnext prompt");
    r.wait_text("Queued: 続き …");
    lua(&mut r.h, "first:select()");
    assert_option(&mut r, "Yes");

    r.h.keys("RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.answers()[0]["result"]["content"], json!({"question_0": "Yes"}));
    assert_eq!(r.prompts()[1][0]["text"], "続き\nnext prompt");
}

#[test]
fn return_at_the_end_of_the_last_answer_line_preserves_the_draft_boundary() {
    let Some(mut r) = running() else { return };
    r.prompt("/script elicit");
    r.wait_state(AgentState::Blocked);
    r.wait_text("Include examples?");
    r.h.type_text("unfinished");
    let at = r
        .text()
        .rfind("\nunfinished")
        .expect("the end of the last option");
    point(&mut r.h, at);
    read_question(&mut r.h).keys("RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.answers()[0]["result"]["content"], json!({"question_0": "No"}));
    assert!(r.text().ends_with("\nunfinished"));
    read_question(&mut r.h).type_text(" draft").keys("RET");
    assert_eq!(r.wait_prompts(2)[1][0]["text"], "unfinished draft");
}

#[test]
fn an_async_codex_form_stays_blocked_past_the_end_of_the_turn() {
    let Some(mut r) = with_live_panel() else { return };
    let marker = r.h.path("finish");
    r.prompt(&format!("/script elicit-async-end {}", marker.display()));
    r.wait_state(AgentState::Blocked);
    r.wait_text("Include examples?");
    std::fs::write(marker, "").expect("let the adapter finish the turn");
    r.wait_text("Turn complete.");
    assert_eq!(r.state(), AgentState::Blocked);
    assert_eq!(acp(&r.h).expect("session").wait_for, Some(WaitFor::Input));
    check_indicators(&mut r, "waiting");
    assert!(r.answers().is_empty());
    answer_form_at(&mut r, "Yes");
    r.wait_text("Form reply:");
    r.wait_state(AgentState::Done);
    assert_eq!(
        r.answers()[0]["result"],
        json!({"action": "accept", "content": {"question_0": "Yes"}})
    );
    assert_eq!(r.prompts().len(), 1);
}

#[test]
fn cancelling_an_idle_codex_question_dismisses_it_without_sending_a_prompt() {
    let Some(mut r) = with_live_panel() else { return };
    let marker = r.h.path("finish");
    r.prompt(&format!("/script elicit-async-end {}", marker.display()));
    r.wait_state(AgentState::Blocked);
    std::fs::write(marker, "").expect("let the adapter finish the turn");
    r.wait_text("Turn complete.");
    check_indicators(&mut r, "waiting");
    run(&mut r.h, "agents.cancel");
    r.wait_text("Form reply:");
    r.wait_state(AgentState::Done);
    assert_eq!(r.answers()[0]["result"], json!({"action": "cancel"}));
    assert_eq!(r.prompts().len(), 1);
    assert!(!r.text().contains("Include examples?"));
}

fn answer_form_at(r: &mut Running, label: &str) {
    let at = r.text().find(label).expect("the option is in the thread");
    point(&mut r.h, at);
    read_question(&mut r.h).keys("RET");
}

#[test]
fn a_codex_form_asks_in_order_and_returns_one_answer_without_sending_the_draft() {
    let Some(mut r) = running() else { return };
    r.prompt("/script elicit-many");
    r.wait_state(AgentState::Blocked);
    r.wait_text("Include examples?");
    r.h.type_text("unfinished draft");
    answer_form_at(&mut r, "Yes");
    r.wait_text("Which format?");
    assert_eq!(r.state(), AgentState::Blocked);
    assert!(r.answers().is_empty());
    assert!(r.text().ends_with("\nunfinished draft"));
    answer_form_at(&mut r, "Plain text");
    r.wait_state(AgentState::Done);
    let answers = r.answers();
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(
        answers[0]["result"],
        json!({"action": "accept", "content": {"question_0": "Yes", "format": "txt"}})
    );
    assert!(r.text().ends_with("\nunfinished draft"));
    assert_eq!(r.prompts().len(), 1);
}

fn answer_in_minibuffer(r: &mut Running, text: &str) {
    wait(&mut r.h, "the answer prompt", |h| {
        h.core()
            .read(|r| {
                let ed = r.editor();
                ned_core::prompt::buffer::innermost(ed, ed.focused_frame()?)
            })
            .expect("read the prompt")
            .is_some()
    });
    assert!(r.answers().is_empty());
    r.h.type_text(text).keys("RET");
    r.wait_state(AgentState::Done);
}

#[test]
fn a_free_text_codex_question_uses_the_minibuffer() {
    let Some(mut r) = running() else { return };
    r.prompt("/script elicit-text");
    r.wait_state(AgentState::Blocked);
    r.wait_text("What is the project called?");
    read_question(&mut r.h).keys("<up> RET");
    answer_in_minibuffer(&mut r, "Example project");
    assert_eq!(
        r.answers()[0]["result"],
        json!({"action": "accept", "content": {"question_0": "Example project"}})
    );
    assert_eq!(r.prompts().len(), 1);
}

#[test]
fn an_async_codex_form_sends_a_custom_answer_in_the_note_field() {
    let Some(mut r) = running() else { return };
    r.prompt("/script elicit-async");
    r.wait_state(AgentState::Blocked);
    r.wait_text("None of the above");
    read_question(&mut r.h).keys("<up> RET");
    answer_in_minibuffer(&mut r, "Only in the appendix");
    let answers = r.answers();
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(
        answers[0]["result"],
        json!({"action": "accept", "content": {
            "question_0": "None of the above", "question_0_note": "Only in the appendix"
        }})
    );
    assert_eq!(r.prompts().len(), 1);
}

#[test]
fn a_codex_form_ignores_early_returns_and_permission_keys_but_accepts_a_double_click() {
    use ned_core::value::Value;
    use std::rc::Rc;

    let Some(mut r) = running() else { return };
    r.prompt("/script elicit");
    r.wait_state(AgentState::Blocked);
    r.wait_text("Include examples?");
    r.h.keys("<up> RET RET");
    assert_option(&mut r, "No");
    assert_eq!(r.state(), AgentState::Blocked);
    assert!(r.answers().is_empty());
    run(read_question(&mut r.h), "agents.allow");
    assert_eq!(r.state(), AgentState::Blocked);
    assert!(r.answers().is_empty());

    let (row, col) =
        r.h.screen()
            .lines()
            .enumerate()
            .find_map(|(row, line)| line.find("Yes").map(|col| (row, col)))
            .expect("the Yes option is visible");
    for clicks in [1, 2] {
        let spec = Value::Map(Rc::new(
            [
                ("row".into(), Value::Int(i64::try_from(row).expect("row"))),
                ("col".into(), Value::Int(i64::try_from(col).expect("column"))),
                ("clicks".into(), Value::Int(clicks)),
            ]
            .into(),
        ));
        ext::pointer::call(&mut r.h, "click", vec![spec]).expect("click Yes");
        if clicks == 1 {
            assert_option(&mut r, "Yes");
            assert_eq!(r.state(), AgentState::Blocked);
            assert!(r.answers().is_empty());
        }
    }
    r.wait_state(AgentState::Done);
    let answers = r.answers();
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(answers[0]["result"]["content"], json!({"question_0": "Yes"}));
    assert_eq!(r.prompts().len(), 1);
}

#[test]
fn withdrawing_a_codex_form_leaves_the_users_draft_alone() {
    let Some(mut r) = running() else { return };
    let marker = r.h.path("withdraw");
    r.prompt(&format!("/script elicit-cancel {}", marker.display()));
    r.wait_state(AgentState::Blocked);
    r.h.type_text("unfinished draft");
    std::fs::write(marker, "").expect("let the adapter withdraw the question");
    r.wait_state(AgentState::Done);
    assert!(r.text().ends_with("\nunfinished draft"));
    assert_eq!(r.answers()[0]["error"]["code"], -32800);
    assert_eq!(r.prompts().len(), 1);
}

#[test]
fn a_yanked_permission_row_in_the_draft_cannot_answer() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission");
    r.wait_text("+new\n");
    let text = r.text();
    let start = text.find("Always allow").expect("the second option");
    select_region(&mut r.h, start, start + "Always allow".len());
    run(&mut r.h, "edit.copy_region");
    point(&mut r.h, text.len());
    run(&mut r.h, "edit.yank");
    assert!(r.text().ends_with("\nAlways allow"));
    point(&mut r.h, text.len() + 1);
    answer_permission(&mut r.h, "agents.answer");
    assert_option(&mut r, "Allow");
    assert!(r.chosen().is_empty());
    assert!(r.text().ends_with("\nAlways allow"));
}

#[test]
fn a_revised_tool_replaces_the_permission_preview_and_direct_choices() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission-revised");
    r.wait_text("Codex asks: Replacement");
    r.wait_text("+second\n");
    let text = r.text();
    assert_eq!(text.matches("Codex asks:").count(), 1, "{text}");
    assert!(!text.contains("+first\n"), "{text}");
    read_question(&mut r.h).keys("C-c C-y");
    assert_option(&mut r, "Allow");
    assert!(r.chosen().is_empty());
    read_question(&mut r.h).keys("C-c C-d");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["reject"]);

    r.prompt("/script permission-command");
    r.wait_text("Codex asks: Check files  $ cat notes.txt");
    r.wait_text("● Check files  $ cat notes.txt");
    assert!(!r.text().contains("Check files  $ ls"));
    read_question(&mut r.h).keys("C-c C-y");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["reject", "allow"]);
}

#[test]
fn enter_picks_the_row_below_the_read_only_diff() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission");
    r.wait_text("Codex asks: Edit (t1)");
    r.wait_text("+new\n");
    let text = r.text();
    let heading = text.find("Codex asks: Edit (t1)").expect("the question");
    let old = heading + text[heading..].find("-old\n").expect("removed text");
    let new = heading + text[heading..].find("+new\n").expect("added text");
    let row = heading + text[heading..].find("Never allow").expect("the last option");
    assert!(heading < old && old < new && new < row, "{text}");
    assert!(text[heading..old].contains("notes.txt"), "{text}");
    assert_eq!(text.matches("+new\n").count(), 1, "{text}");
    point(&mut r.h, new);
    r.h.keys("C-d");
    assert_eq!(r.text(), text);
    point(&mut r.h, row);
    read_question(&mut r.h).keys("RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["never"]);
    r.wait_text("× notes.txt  +1 -1");
    let text = r.text();
    assert!(
        text.contains("You chose: Never allow") && !text.contains("asks:"),
        "{text}"
    );
    assert!(
        text.contains("-old\n") && text.contains("+new\n") && text.find("+new") < text.find("You chose"),
        "{text}"
    );
    r.h.type_text("next");
    assert!(r.text().ends_with("\nnext"), "{}", r.text());
}

#[test]
fn cancelling_with_an_open_call_clears_the_question_and_keeps_the_draft() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission-then-cancel");
    r.wait_text("Codex asks: Edit (t1)");
    r.prompt("queued");
    r.prompt("together");
    r.h.type_text("try again");
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    let text = r.text();
    assert_eq!(text.matches("○ notes.txt").count(), 1, "{text}");
    assert!(!text.contains("asks:") && !text.contains("You chose:"), "{text}");
    assert!(text.ends_with("\ntry again"), "{text}");
    r.h.keys("M-p");
    assert!(r.text().ends_with("queued\n\ntogether"));
    run(&mut r.h, "composer.next");
    assert!(r.text().ends_with("try again"));
    assert_eq!(
        r.answers()[0]["result"]["outcome"],
        json!({"outcome": "cancelled"})
    );
    r.h.keys("C-c C-c");
    let sent = r.wait_prompts(2);
    assert_eq!(sent[1], json!([{"type": "text", "text": "try again"}]));
    r.wait_state(AgentState::Done);
}

#[test]
fn the_hints_follow_the_users_keys() {
    let Some(mut r) = running() else { return };
    lua(
        &mut r.h,
        "ned.keymap.set('agent-conversation', 'C-c C-l', ned.cmd.agents.allow)",
    );
    r.prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    assert!(r.text().contains("  C-c C-l  Allow\n"), "{}", r.text());
    read_question(&mut r.h).keys("C-c C-l");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["allow"]);
}

#[test]
fn changing_mode_requires_enter_on_the_option() {
    let Some(mut r) = running() else { return };
    for (command, first, chosen) in [
        (
            "agents.allow_always",
            "Yes, and use auto mode",
            "bypassPermissions",
        ),
        ("agents.allow", "Yes, and manually approve edits", "default"),
    ] {
        r.prompt("/script exit-plan-mode");
        r.wait_state(AgentState::Blocked);
        answer_permission(&mut r.h, command);
        assert_eq!(r.state(), AgentState::Blocked);
        assert_option(&mut r, first);
        if chosen == "bypassPermissions" {
            r.h.keys("<down>");
            assert_option(&mut r, "Yes, and bypass permissions");
        }
        r.h.keys("RET");
        assert_eq!(r.state(), AgentState::Blocked);
        read_question(&mut r.h).keys("RET");
        r.wait_state(AgentState::Done);
        assert_eq!(r.chosen().last().map(String::as_str), Some(chosen));
    }
    assert!(said(&r.h, "codex: Yes, and manually approve edits"));
    r.prompt("/script exit-plan-mode");
    r.wait_state(AgentState::Blocked);
    answer_permission(&mut r.h, "agents.deny");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen().last().map(String::as_str), Some("plan"));
}

#[test]
fn deny_without_a_rejection_option_leaves_the_question_open() {
    let Some(mut r) = running() else { return };
    r.prompt("/script unknown-option-kind");
    r.wait_state(AgentState::Blocked);
    answer_permission(&mut r.h, "agents.deny");
    assert!(said(&r.h, "no option to deny once"));
    assert!(r.chosen().is_empty());
    assert_eq!(r.state(), AgentState::Blocked);
    answer_permission(&mut r.h, "agents.answer");
    r.h.keys("<down>");
    assert_option(&mut r, "Sometimes");
    read_question(&mut r.h).keys("RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["sometimes"]);
}

#[test]
fn repeated_permission_names_can_be_chosen_by_their_distinct_labels() {
    let Some(mut r) = running() else { return };
    r.prompt("/script repeated-names");
    r.wait_state(AgentState::Blocked);
    let text = r.text();
    let choice = "Yes (allow_always, project)";
    assert!(
        text.contains("Yes (allow_once, once)") && text.contains(choice),
        "{text}"
    );
    assert!(text.contains("  reject\n"), "{text}");
    answer_permission(&mut r.h, "agents.answer");
    r.h.keys("<down> <down>");
    assert_option(&mut r, choice);
    read_question(&mut r.h).keys("RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["project"]);
    assert!(r.text().contains(&format!("You chose: {choice}")));
}

#[test]
fn a_finished_tool_cannot_leave_an_unseen_question_behind_another() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission-ended");
    r.wait_text("Codex asks: Edit (a)");
    r.wait_text("× b.txt");
    read_question(&mut r.h).keys("C-c C-y");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["allow"]);
    assert!(
        r.answers()
            .iter()
            .any(|m| m["result"]["outcome"]["outcome"] == "cancelled")
    );
    assert!(!r.text().contains("asks:"));
}

#[test]
fn new_and_revised_questions_require_time_to_read_in_the_thread_and_banner() {
    for from_file in [false, true] {
        let Some(mut r) = running() else { return };
        if from_file {
            let frame = r.h.update(|cx| cx.editor().focused_frame()).expect("frame");
            r.h.send(ned_display::UiMsg::Resize {
                frame,
                size_px: (320 * 8, 24 * 20),
                scale: 1.0,
            });
            run(&mut r.h, "window.split_right");
            lua(
                &mut r.h,
                "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
            );
        }
        r.api_prompt("/script permission-follow-up");
        r.wait_text("Codex asks: Edit (first)");
        run(&mut r.h, "agents.allow");
        assert!(said(&r.h, "New question: Edit (first)"));
        if from_file {
            answer_permission(&mut r.h, "agents.allow");
        } else {
            read_question(&mut r.h).keys("C-c C-y");
        }
        r.wait_text("Codex asks: Edit (second)");
        for (turn, question) in ["Edit (second)", "Check files  $ cat notes.txt"]
            .into_iter()
            .enumerate()
        {
            if turn == 1 {
                r.api_prompt("/script permission-command");
                r.wait_text("Codex asks: Check files  $ cat notes.txt");
            }
            run(&mut r.h, "agents.allow");
            run(&mut r.h, "agents.deny");
            if !from_file {
                r.h.keys("<up> RET");
                assert_option(&mut r, "Reject");
            }
            assert!(said(&r.h, &format!("New question: {question}")));
            assert!(r.text().contains(&format!("Codex asks: {question}")));
            assert_eq!(r.chosen().len(), turn + 1);
            if from_file {
                answer_permission(&mut r.h, "agents.deny");
                assert_eq!(
                    lua(&mut r.h, "return ned.buffer.current().name").as_str(),
                    Some("scratch")
                );
            } else {
                read_question(&mut r.h).keys("RET");
            }
            r.wait_state(AgentState::Done);
        }
        assert_eq!(r.chosen(), ["allow", "reject", "reject"]);
    }
}

#[test]
fn time_in_a_hidden_buffer_or_an_unpresented_snapshot_does_not_count() {
    use ned_core::view::ops;

    let Some(mut r) = running() else { return };
    r.prompt("/script permission");
    r.wait_text("+new\n");
    let b = r.thread;
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    read_question(&mut r.h).hold_snapshots(true);
    r.h.update(|cx| {
        let ed = cx.editor();
        let view = ed
            .focused_view(ed.focused_frame().expect("frame"))
            .expect("window");
        ops::show(ed, view, b).expect("thread");
    });
    read_question(&mut r.h).hold_snapshots(false).keys("C-c C-y");
    assert!(said(&r.h, "New question: Edit (t1)"));
    assert!(r.chosen().is_empty());
    read_question(&mut r.h).keys("C-c C-d");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["reject"]);
}

fn physical_key(h: &mut Harness, spec: &str, held: Option<ned_base::InputSeq>) -> ned_base::InputSeq {
    use ned_display::{InputEvent, InputOrigin, KeyInput, UiMsg, chord_of};

    let seq = h.snapshot().input_seq.next();
    let press = held.unwrap_or(seq);
    let mut key = KeyInput::spec(spec).remove(0);
    key.press = press;
    key.repeat = held.is_some();
    let chord = chord_of(&key, &Default::default()).expect("chord");
    h.send(UiMsg::Input(InputEvent::Key {
        seq,
        key,
        chord,
        interrupt: None,
        bypassed: false,
        origin: InputOrigin::Interactive,
    }));
    press
}

#[test]
fn a_new_list_row_needs_reading_time_and_a_held_key_cannot_answer_its_successor() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission-follow-up");
    r.wait_text("Edit (first)");
    run(read_question(&mut r.h), "agents.list");
    wait(&mut r.h, "the first task", |h| {
        h.buffer("agents").contains("Edit (first)")
    });
    r.h.keys("y");
    assert!(said(&r.h, "New question: Edit (first)"));
    assert!(r.chosen().is_empty());
    let press = physical_key(read_question(&mut r.h), "y", None);
    wait(&mut r.h, "the second task", |h| {
        h.buffer("agents").contains("Edit (second)")
    });
    physical_key(read_question(&mut r.h), "y", Some(press));
    assert_eq!(r.state(), AgentState::Blocked);
    r.h.keys("n");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["allow", "reject"]);
}

#[test]
fn enter_twice_on_an_option_leaves_an_unfinished_draft_alone() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission");
    r.wait_text("+new\n");
    r.h.type_text("unfinished draft");
    let at = r.text().find("Always allow").expect("the option");
    point(&mut r.h, at);
    let press = physical_key(read_question(&mut r.h), "RET", None);
    r.h.keys("RET");
    r.wait_state(AgentState::Done);
    physical_key(read_question(&mut r.h), "RET", Some(press));
    assert_eq!(r.chosen(), ["always"]);
    assert_eq!(r.prompts().len(), 1);
    assert!(r.text().ends_with("unfinished draft"));
    r.h.type_text("!").keys("RET");
    assert_eq!(r.wait_prompts(2)[1][0]["text"], "unfinished draft!");
}

#[test]
fn next_waiting_finds_the_question_but_preserves_a_draft_right_below_it() {
    let Some(mut r) = running() else { return };
    let frame = r.h.update(|cx| cx.editor().focused_frame()).expect("frame");
    r.h.send(ned_display::UiMsg::Resize {
        frame,
        size_px: (110 * 8, 14 * 20),
        scale: 1.0,
    });
    r.prompt("/script permission-stream");
    r.wait_text("Codex asks: Edit (t1)");
    r.wait_text("Still working.");
    assert!(!r.h.screen().contains("Codex asks:"), "{}", r.h.screen());
    read_question(&mut r.h).keys("C-c C-y");
    assert_option(&mut r, "Allow");
    assert!(r.chosen().is_empty());
    let end = r.text().len();
    point(&mut r.h, end);
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    run(&mut r.h, "agents.next_waiting");
    assert!(r.h.screen().contains("Codex asks: Edit (t1)"), "{}", r.h.screen());
    read_question(&mut r.h).keys("C-c C-d");
    r.wait_state(AgentState::Done);

    r.show();
    r.prompt("/script codex-permission");
    r.wait_state(AgentState::Blocked);
    r.h.type_text("half a draft").keys("<left>");
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    run(&mut r.h, "agents.next_waiting");
    r.h.type_text("X");
    assert!(r.text().ends_with("half a drafXt"), "{}", r.text());
    read_question(&mut r.h).keys("C-c C-y");
    r.wait_state(AgentState::Done);
    assert!(r.text().ends_with("half a drafXt"));
}

#[test]
fn parallel_questions_are_shown_and_answered_one_at_a_time() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission-parallel");
    r.wait_text("Codex asks: Edit (a)");
    r.h.settle();
    assert!(!r.text().contains("asks: Edit (b)"), "{}", r.text());
    let first = acp(&r.h).expect("the session").request;
    read_question(&mut r.h).keys("C-c C-y");
    r.wait_text("Codex asks: Edit (b)");
    let text = r.text();
    assert!(!text.contains("asks: Edit (a)"), "{text}");
    let answer = text.find("You chose: Allow").expect("the first answer");
    let next = text.find("● b.txt").expect("the second tool");
    assert!(answer < next, "{text}");
    let second = acp(&r.h).expect("the session");
    assert_eq!(second.state, AgentState::Blocked);
    assert_eq!(second.reason.as_deref(), Some("Edit (b)"));
    assert_eq!(
        second.request,
        first + 1,
        "the next question is announced as well"
    );
    run(&mut r.h, "agents.allow");
    assert!(said(&r.h, "New question: Edit (b)"));
    assert_eq!(r.state(), AgentState::Blocked);
    r.prompt("/script late-results");
    read_question(&mut r.h).keys("C-c C-d");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["allow", "reject"]);
    let text = r.text();
    assert!(text.contains("✓ a.txt"), "{text}");
    assert!(!text.contains("Tool call"), "{text}");
    r.insert_in_scratch("All done.");
}

fn banner(h: &mut Harness) -> Option<String> {
    h.update(|cx| {
        let ed = cx.editor();
        let (_, banner) = ed
            .buffers
            .iter()
            .find(|(_, b)| b.name().starts_with("agent-banner"))?;
        Some(banner.text().slice(0..banner.text().len()).to_string())
    })
}

#[test]
fn a_question_the_agent_takes_back_leaves_nothing_behind() {
    let Some(mut r) = running() else { return };
    r.prompt("/script cancel-request");
    // The thread shows its banner only when another window is selected.
    run(&mut r.h, "window.split_right");
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    r.wait_state(AgentState::Done);
    r.h.settle();
    assert_eq!(banner(&mut r.h), None);
    assert!(!r.text().contains("asks:"), "{}", r.text());
    assert!(r.text().contains("× notes.txt"), "{}", r.text());
    assert!(r.chosen().is_empty());
    run(&mut r.h, "agents.allow");
    assert!(said(&r.h, "No waiting agents"), "{}", r.h.buffer("Messages"));
}

fn two_questions(first_prompt: &str) -> Option<(Running, String, String)> {
    let mut r = running()?;
    let frame = r.h.update(|cx| cx.editor().focused_frame()).expect("a frame");
    r.h.send(ned_display::UiMsg::Resize {
        frame,
        size_px: (480 * 8, 24 * 20),
        scale: 1.0,
    });
    r.prompt(first_prompt);
    r.wait_state(AgentState::Blocked);
    run(&mut r.h, "window.split_right");
    set_adapter(&mut r.h, &fake().expect("the fake"), &[]);
    run(&mut r.h, "agents.new_here");
    let first = r.session.id;
    let other = |h: &Harness| {
        h.core()
            .read(|r| hub::sessions(r.editor()).into_iter().find(|s| s.id != first))
            .expect("a read")
    };
    wait(&mut r.h, "the second agent", |h| {
        other(h).is_some_and(|s| s.state == AgentState::Idle)
    });
    let second = other(&r.h).expect("the second agent");
    let first_name = r.name();
    let second_name = r.h.update(|cx| second.name(cx.editor()));
    r.prompt("/script codex-permission");
    wait(&mut r.h, "both questions", |h| {
        other(h).is_some_and(|s| s.state == AgentState::Blocked)
    });
    Some((r, first_name, second_name))
}

#[test]
fn a_conversation_keeps_its_keys_and_a_banner_only_offers_available_answers() {
    let Some((mut r, first, second)) = two_questions("/script permission-command") else {
        return;
    };
    r.wait_text("Codex asks: Check files  $ cat notes.txt");
    let shown = banner(&mut r.h).expect("the other conversation");
    assert!(
        shown.contains(&format!("{first} needs you: Check files")),
        "{shown}"
    );
    assert!(!shown.contains(" allow") && !shown.contains(" deny"), "{shown}");
    read_question(&mut r.h).keys("C-c C-y");
    wait(&mut r.h, "the focused answer", |h| {
        h.buffer(&second).contains("You chose: Yes, proceed")
    });
    assert!(r.chosen().is_empty());
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    let shown = banner(&mut r.h).expect("keys from the file");
    assert!(shown.contains(" allow") && shown.contains(" deny"), "{shown}");
    assert!(!shown.contains("allow always"), "{shown}");
    answer_permission(&mut r.h, "agents.allow");
    r.wait_text("You chose: Allow");
}

#[test]
fn a_key_from_code_picks_between_banners_then_answers_the_only_remaining_one() {
    let Some((mut r, first_name, second_name)) = two_questions("/script permission") else {
        return;
    };
    run(&mut r.h, "window.split_right");
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    answer_permission(&mut r.h, "agents.deny");
    wait(&mut r.h, "the banner picker", |h| {
        h.screen().lines().any(|row| {
            row.starts_with("Agent ")
                && row.split_whitespace().any(|item| item == first_name)
                && row.split_whitespace().any(|item| item == second_name)
        })
    });
    r.h.type_text(&second_name).keys("RET");
    wait(&mut r.h, "the second answer", |h| {
        h.buffer(&second_name).contains("You chose: No,")
    });
    assert!(r.chosen().is_empty());
    run(&mut r.h, "agents.deny");
    assert!(said(&r.h, "New question: Edit (t1)"));
    assert!(!r.text().contains("You chose:"));
    answer_permission(&mut r.h, "agents.deny");
    r.wait_text("You chose: Reject");
}

#[test]
fn an_unselected_thread_carries_a_banner_with_the_keys_until_it_is_answered() {
    check_banner("emacs", "M-m a y allow   M-m a Y allow always   M-m a N deny");
    check_banner(
        "ned-adv360",
        "M-m z y allow   M-m z Y allow always   M-m z N deny",
    );
}

#[test]
fn two_queued_returns_cannot_approve_an_unseen_permission() {
    for scheme in ["emacs", "ned-adv360"] {
        let Some(mut r) = running() else { return };
        use_scheme(&mut r.h, scheme);
        lua(
            &mut r.h,
            "ned.opt.prompt.layout = 'inline'; ned.opt.prompt.inline_reveal = 'typing'",
        );
        r.h.hold_snapshots(true);
        r.api_prompt("/script exit-plan-mode");
        r.wait_state(AgentState::Blocked);
        answer_permission(&mut r.h, "agents.answer");
        assert_option(&mut r, "Yes, and use auto mode");
        read_question(&mut r.h)
            .keys("RET RET")
            .keys("RET")
            .hold_snapshots(false)
            .settle();
        wait(&mut r.h, "the question", |h| {
            h.screen().contains("Codex asks: Ready to code?")
        });
        assert!(r.h.screen().contains("Yes, and use auto mode"), "{scheme}");
        assert_eq!(r.state(), AgentState::Blocked, "{scheme}");
        assert!(r.chosen().is_empty(), "{scheme}");
        read_question(&mut r.h).keys("RET");
        r.wait_state(AgentState::Done);
        assert_eq!(r.chosen(), ["auto"], "{scheme}");
    }
}

fn check_banner(scheme: &str, expected: &str) {
    let Some(mut r) = running() else { return };
    use_scheme(&mut r.h, scheme);
    // Each half needs room for the full question and all three keys.
    let frame = r.h.update(|cx| cx.editor().focused_frame()).expect("a frame");
    r.h.send(ned_display::UiMsg::Resize {
        frame,
        size_px: (200 * 8, 24 * 20),
        scale: 1.0,
    });
    run(&mut r.h, "window.split_right");
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))
         ned.modal.enter('insert')",
    );
    let id = r.session.id;
    r.api_prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    r.wait_text("  C-c C-y  Allow\n");
    let shown = banner(&mut r.h).expect("a banner");
    assert!(
        shown.contains("needs you: Edit (t1)") && shown.contains(expected),
        "{shown}"
    );
    r.h.update(|cx| hub::cancel(cx, id)).expect("cancelled");
    wait(&mut r.h, "over", |h| {
        acp(h).is_some_and(|s| matches!(s.state, AgentState::Idle | AgentState::Done))
    });
    assert_eq!(banner(&mut r.h), None);
    assert!(!r.text().contains("asks:"), "{}", r.text());

    // A full banner and a visible option show the scope of a standing grant.
    r.api_prompt("/script permission");
    r.wait_text("Always allow");
    assert!(r.h.screen().contains("Always allow"), "{}", r.h.screen());
    let key = if scheme == "emacs" { "M-m a Y" } else { "M-m z Y" };
    read_question(&mut r.h).keys(key);
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["always"]);
    assert_eq!(
        lua(&mut r.h, "return ned.buffer.current().name").as_str(),
        Some("scratch")
    );

    // Put the scope underneath the conversation's own banner.
    r.api_prompt("/script codex-permission printf");
    r.wait_text("Yes, and don't ask again");
    let b = r.thread;
    let at = r.text().find("Yes, and don't ask again").expect("standing grant");
    let window = r.h.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let view = ed.frames[frame]
            .tab()
            .expect("tab")
            .windows()
            .into_iter()
            .find(|&v| ed.views[v].buffer == b)
            .expect("thread");
        let line = ed.buffers.get(b).expect("thread").text().line_of(at);
        let v = &mut ed.views[view];
        v.sels = ned_text::SelectionSet::new(at);
        let mut top = v.layout.top();
        top.block = line;
        top.row = 0;
        top.px = 0;
        v.layout.set_top(top);
        view
    });
    read_question(&mut r.h);
    let snap = &r.h.snapshot().frames[0];
    let thread = snap.views.iter().find(|v| v.id == window).expect("thread");
    let ned_display::ViewContent::Text(text) = &thread.content else {
        panic!("thread text")
    };
    let row = &text.rows[0];
    assert!(row.text.ends_with("commands that start with `printf`"));
    let last = row.map.stops.last().expect("end of scope");
    let area = thread.text_area();
    let right = area.x.saturating_add_unsigned(last.x + last.w);
    assert!(right <= area.right());
    assert!(snap.floats.iter().any(|f| {
        f.rows.iter().any(|row| row.text.contains("needs you: printf"))
            && f.rect.contains(right - 1, area.y + text.top_px)
    }));
    r.h.keys(key);
    assert_option(&mut r, "commands that start with `printf`");
    r.h.keys("RET");
    assert!(r.text().contains("Codex asks: printf"));
    assert_eq!(r.chosen(), ["always"]);
    read_question(&mut r.h).keys("RET");
    r.wait_state(AgentState::Done);
    assert_eq!(r.chosen(), ["always", "accept_execpolicy_amendment"]);
}

#[test]
fn a_prompt_over_the_api_waits_for_its_own_turn_and_is_refused_while_the_agent_asks() {
    let Some(mut r) = running() else { return };
    let id = r.session.id;
    let settled = || {
        Some(PromptWait {
            until: SETTLED.to_vec(),
            limit: Some(Duration::from_secs(20)),
        })
    };
    let (state, refused) = std::sync::mpsc::channel::<Result<AgentState, AgentError>>();
    let tell = state.clone();
    r.h.run("prompt", move |core| async move {
        tell.send(api::prompt(&core, id, "hello", settled()).await)
            .expect("heard");
    });
    let mut heard = None;
    for _ in 0..400 {
        r.h.settle();
        heard = refused.try_recv().ok();
        if heard.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(heard, Some(Ok(AgentState::Done))), "{heard:?}");
    r.show();
    r.prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    let tell = state.clone();
    r.h.run("prompt", move |core| async move {
        tell.send(api::prompt(&core, id, "more", None).await)
            .expect("heard");
    });
    r.h.settle();
    let refused = refused.try_recv().expect("answered at once");
    assert!(matches!(refused, Err(AgentError::Blocked(_))), "{refused:?}");
    let read = r.h.run("read", move |core| async move {
        api::read(&core, id, api::Source::Recent(2)).await.expect("read")
    });
    let read = read.expect("the transcript");
    assert!(read.contains("Never allow") && !read.contains("> "), "{read}");
}

#[test]
fn a_read_gives_unsaved_text_and_refuses_what_agents_may_not_see() {
    let files = [
        ("a.txt", "saved\nsecond\nthird\n"),
        (".env", "SECRET=1\n"),
        ("latin.txt", "ok\n"),
    ];
    let Some(mut r) = running_with("ok", &files) else {
        return;
    };
    std::fs::write(r.h.path("latin.txt"), b"caf\xe9\n").expect("written");
    let b = open_file(&mut r.h, "a.txt");
    assert!(r.h.buffer("a.txt").starts_with("saved"));
    r.h.update(|cx| {
        cx.edit(b)
            .and_then(|mut tx| tx.replace(0..5, "typed"))
            .expect("edited");
    });
    r.h.settle();
    let at = |name: &str| r.h.path(name).to_string_lossy().into_owned();
    let outside = std::env::current_exe().expect("this program");
    let requests = json!([
        {"path": at("a.txt")},
        {"path": at("a.txt"), "line": 2, "limit": 1},
        {"path": at("no such file")},
        {"path": at(".env")},
        {"path": at("latin.txt")},
        {"path": outside.to_string_lossy()},
        {"path": at("../") + "/outside.txt"},
    ]);
    r.show();
    r.prompt(&format!("/script fs-read {requests}"));
    r.wait_state(AgentState::Done);
    let answers = r.answers();
    assert_eq!(answers[0]["result"]["content"], "typed\nsecond\nthird\n");
    assert_eq!(answers[1]["result"]["content"], "second\n");
    assert_eq!(answers[2]["error"]["code"], -32002, "{}", answers[2]);
    let error = |n: usize| {
        answers[n]["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    assert!(error(3).contains("excluded"), "{}", answers[3]);
    assert!(error(4).contains("is not UTF-8 text"), "{}", answers[4]);
    assert!(error(5).contains("is outside"), "{}", answers[5]);
    assert!(error(6).contains("is outside"), "{}", answers[6]);
}

fn review(h: &mut Harness) -> BufferId {
    let find = |h: &Harness| {
        h.core()
            .read(|r| {
                let mut buffers = r.editor().buffers.iter();
                buffers
                    .find(|(_, b)| b.name().starts_with("proposal:"))
                    .map(|(id, _)| id)
            })
            .ok()
            .flatten()
    };
    wait(h, "a review", |h| find(h).is_some());
    h.settle();
    find(h).expect("the review")
}

#[test]
fn a_write_is_a_proposal_the_user_decides_on() {
    let Some(mut r) = running_with("ok", &[("a.txt", "old\n")]) else {
        return;
    };
    let target = r.h.path("a.txt");
    let script = format!("/script fs-write {}", target.display());
    for (keep, now) in [(false, "old\n"), (true, "written by ned-test-acp\n")] {
        r.show();
        r.prompt(&script);
        let b = review(&mut r.h);
        let session = acp(&r.h).expect("the session");
        assert_eq!(session.state, AgentState::Blocked);
        assert_eq!(session.reason.as_deref(), Some("review a.txt"));
        assert!(
            r.text().contains("Codex waits for your review of a.txt."),
            "{}",
            r.text()
        );
        r.h.update(|cx| ned_term::placement::show(cx, r.thread, Placement::Window));
        run(&mut r.h, "agents.allow");
        assert_eq!(
            r.h.update(|cx| ned_core::list::target::selected_window(cx.editor())
                .map(|v| cx.editor().views[v].buffer)),
            Some(b)
        );
        assert_eq!(r.state(), AgentState::Blocked);
        if keep {
            run(&mut r.h, "review.keep_all");
            run(&mut r.h, "review.finish");
        } else {
            run(&mut r.h, "review.abort");
        }
        r.wait_state(AgentState::Done);
        assert_eq!(std::fs::read_to_string(&target).expect("the file"), now);
        let answer = r.answers().pop().expect("an answer");
        if keep {
            assert!(answer.get("error").is_none(), "{answer}");
        } else {
            assert_eq!(answer["error"]["message"], "the user rejected the write");
        }
    }
}

#[test]
fn a_hard_link_uses_the_visiting_buffer_only_while_it_names_the_same_file() {
    let Some(mut r) = running_with(
        "ok",
        &[("a.txt", "old\n"), (".env", "private\n"), ("clean.txt", "old\n")],
    ) else {
        return;
    };
    let mut requests = Vec::new();
    for (file, alias) in [("a.txt", "other.txt"), (".env", "hidden.txt")] {
        let path = r.h.path(alias);
        std::fs::hard_link(r.h.path(file), &path).expect("a hard link");
        let b = open_file(&mut r.h, file);
        r.h.update(|cx| cx.edit(b).expect("writable").insert(0, "my ").expect("edited"));
        requests.push(json!({"path": path}));
    }
    r.h.settle();
    r.show();
    r.prompt(&format!("/script fs-read {}", json!(requests)));
    r.wait_state(AgentState::Done);
    let answers = r.answers();
    assert_eq!(answers[0]["result"]["content"], "my old\n");
    assert!(
        answers[1]["error"]["message"]
            .as_str()
            .expect("refused")
            .contains("excluded")
    );

    let alias = r.h.path("alias.txt");
    let original = r.h.path("clean.txt");
    std::fs::hard_link(&original, &alias).expect("a hard link");
    open_file(&mut r.h, "clean.txt");
    r.show();
    r.prompt(&format!("/script fs-write {}", alias.display()));
    let b = review(&mut r.h);
    r.h.update(|cx| ned_term::placement::show(cx, b, Placement::Window));
    run(&mut r.h, "review.keep_all");
    std::fs::rename(&alias, r.h.path("backup.txt")).expect("move the link");
    std::fs::write(&alias, "replacement\n").expect("replace it");
    run(&mut r.h, "review.finish");
    wait(&mut r.h, "a changed link", |h| {
        said(h, "alias.txt changed on disk")
    });
    assert_eq!(r.h.buffer("clean.txt"), "old\n");
    assert_eq!(std::fs::read_to_string(original).expect("original"), "old\n");
    assert_eq!(
        std::fs::read_to_string(alias).expect("replacement"),
        "replacement\n"
    );
    run(&mut r.h, "review.abort");
    r.wait_state(AgentState::Done);
    assert!(r.answers().last().expect("answer").get("error").is_some());
}

#[test]
fn keeping_a_write_in_a_dirty_buffer_does_not_report_a_save() {
    let Some(mut r) = running_with("ok", &[("a.txt", "old\n")]) else {
        return;
    };
    let file = open_file(&mut r.h, "a.txt");
    r.h.update(|cx| cx.edit(file).expect("writable").insert(0, "my ").expect("edited"));
    let target = r.h.path("a.txt");
    let script = format!("/script fs-write {}", target.display());
    r.show();
    r.prompt(&script);
    let b = review(&mut r.h);
    r.h.update(|cx| ned_term::placement::show(cx, b, Placement::Window));
    run(&mut r.h, "review.keep_all");
    run(&mut r.h, "review.finish");
    r.wait_state(AgentState::Done);
    assert_eq!(r.h.buffer("a.txt"), "written by ned-test-acp\n");
    // The second request matches the buffer exactly, but still has no receipt.
    r.show();
    r.prompt(&script);
    r.wait_prompts(2);
    r.wait_state(AgentState::Done);
    let answers = r.answers();
    assert_eq!(answers.len(), 2);
    for reply in answers {
        assert!(
            reply["error"]["message"]
                .as_str()
                .expect("conflict")
                .contains("not saved")
        );
    }
    assert_eq!(std::fs::read_to_string(target).expect("disk"), "old\n");
}

#[test]
fn withdrawing_a_write_preserves_list_edits_before_and_after_commit() {
    use ned_core::list::editable;
    for committed in [false, true] {
        let Some(mut r) = running_with("ok", &[("a.txt", "old\n")]) else {
            return;
        };
        let path = r.h.path("a.txt");
        r.prompt(&format!("/script fs-write {}", path.display()));
        let b = review(&mut r.h);
        r.h.run("edit", move |core| async move { editable::start(&core, b).await })
            .expect("started")
            .expect("editing");
        r.h.update(|cx| {
            let at = editable::field_ranges(cx.editor(), b)[0].start;
            cx.edit(b).expect("writable").insert(at, "mine ").expect("typed");
        });
        if committed {
            r.h.run(
                "commit",
                move |core| async move { editable::commit(&core, b).await },
            )
            .expect("ended")
            .expect("committed");
        }
        let id = r.session.id;
        r.h.update(|cx| hub::cancel(cx, id)).expect("cancelled");
        r.h.settle();
        assert!(
            r.h.buffer("a.txt (unsaved proposal)")
                .contains("mine written by ned-test-acp")
        );
        assert_eq!(std::fs::read_to_string(path).expect("disk"), "old\n");
    }
}

#[test]
fn stopping_the_turn_closes_the_review_of_a_write() {
    let Some(mut r) = running_with("ok", &[("a.txt", "old\n")]) else {
        return;
    };
    let target = r.h.path("a.txt");
    r.prompt(&format!("/script fs-write {}", target.display()));
    let b = review(&mut r.h);
    let id = r.session.id;
    r.h.update(|cx| hub::cancel(cx, id)).expect("cancelled");
    r.h.settle();
    assert!(r.h.update(|cx| cx.editor().buffers.get(b).is_none()), "closed");
    wait(&mut r.h, "over", |h| {
        acp(h).is_some_and(|s| matches!(s.state, AgentState::Idle | AgentState::Done))
    });
    assert!(r.answers().pop().expect("an answer").get("error").is_some());
    assert_eq!(std::fs::read_to_string(&target).expect("the file"), "old\n");
    let secret = r.h.path(".env");
    r.show();
    r.prompt(&format!("/script fs-write {}", secret.display()));
    r.wait_state(AgentState::Done);
    let refused = r.answers().pop().expect("an answer");
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|why| why.contains("excluded")),
        "{refused}"
    );
}

#[test]
fn the_code_button_copies_its_own_block_and_leaves_the_cursor_in_the_draft() {
    use ned_core::value::Value;
    use std::rc::Rc;

    let Some(mut r) = running() else { return };
    let first = "fn first() {\n\tcall();\n}";
    r.api_prompt(&format!("Examples\n\n```rust\n{first}\n```\n\n```\nsecond\n```"));
    r.wait_state(AgentState::Done);
    r.wait_text("    second\n");
    r.h.type_text("my draft");
    let screen = r.h.screen();
    assert!(!screen.contains("Copy"), "{screen}");
    let buttons: Vec<_> = screen
        .lines()
        .enumerate()
        .filter_map(|(row, line)| {
            line.split_once('\u{ebcc}')
                .map(|(before, _)| (row, before.chars().count()))
        })
        .collect();
    assert_eq!(buttons.len(), 2, "{screen}");
    let (row, col) = buttons[0];
    assert!(col > 40, "{screen}");
    let spec = Value::Map(Rc::new(
        [
            ("row".into(), Value::Int(i64::try_from(row).expect("row"))),
            ("col".into(), Value::Int(i64::try_from(col).expect("column"))),
        ]
        .into(),
    ));
    ext::pointer::call(&mut r.h, "click", vec![spec]).expect("click the copy icon");
    ext::call(&mut r.h, "clip", "wait_for", vec![first.into()]).expect("the first block's source");
    r.h.type_text(" stays here");
    let text = r.text();
    assert!(text.ends_with("\nmy draft stays here"));
    point(&mut r.h, text.rfind('\u{ebcc}').expect("second button"));
    r.h.keys("RET");
    ext::call(&mut r.h, "clip", "wait_for", vec!["second".into()]).expect("second block");
    assert_eq!(r.text(), text);
    assert_eq!(r.prompts().len(), 1);
}

#[test]
fn the_code_commands_select_and_copy_the_original_wrapped_block_at_point() {
    let Some(mut r) = running() else { return };
    let token = "0123456789abcdef".repeat(7);
    let code = format!("first line  \n\t{token}\n\nlast line");
    r.api_prompt(&format!(
        "Examples\n\n```\nother\n```\n\n```\n{code}\n```\n\nAfter."
    ));
    r.wait_state(AgentState::Done);
    r.wait_text("  After.");
    r.h.type_text("keep this");
    let text = r.text();
    let (_, reply) = text.split_once("You said:").expect("answer");
    assert!(!reply.contains(&token), "the token should wrap");
    run(&mut r.h, "agents.copy_code");
    assert!(said(&r.h, "No code block at point"));
    point(&mut r.h, text.rfind("last line").expect("rendered code"));
    r.h.keys("C-c C-l");
    ext::call(&mut r.h, "clip", "wait_for", vec![code.as_str().into()]).expect("original source");
    run(&mut r.h, "agents.select_code");
    r.h.update(|cx| {
        let ed = cx.editor();
        ed.flush(r.thread);
        let view = ed.view_showing(r.thread).expect("thread");
        assert_eq!(
            ned_core::prompt::region_text(ed, view).as_deref(),
            Some(code.as_str())
        );
    });
    assert_eq!(r.text(), text);
    assert_eq!(r.prompts().len(), 1);
}

#[test]
fn copying_several_code_blocks_keeps_each_source_and_plain_selections_separate() {
    let Some(mut r) = running() else { return };
    let first = "first line\n\tindented";
    let token = "0123456789abcdef".repeat(7);
    let second = format!("second line\n\t{token}\nlast line");
    r.api_prompt(&format!(
        "Examples\n\n```\n{first}\n```\n\nBetween.\n\n```\n{second}\n```\n\nAfter."
    ));
    r.wait_state(AgentState::Done);
    r.wait_text("  After.");
    r.h.type_text("my draft");
    let text = r.text();
    let (_, answer) = text.split_once("You said:").expect("answer");
    assert!(!answer.contains(&token), "the second block should wrap");
    let one = text.rfind("first line").expect("first block");
    let two = text.rfind("second line").expect("second block");
    lua(
        &mut r.h,
        &format!("ned.window.current():set_selections({{ {one}, {two} }}, {{ primary = 2 }})"),
    );
    run(&mut r.h, "agents.select_code");
    r.h.update(|cx| {
        let ed = cx.editor();
        let view = ed.view_showing(r.thread).expect("thread");
        assert_eq!(ed.views[view].sels.len(), 2);
        assert_eq!(
            ned_core::prompt::region_text(ed, view).as_deref(),
            Some(second.as_str())
        );
    });
    r.h.keys("M-w");
    let copied = r.h.update(|cx| cx.editor().kill.current().expect("copy").clone());
    assert_eq!(copied.parts.len(), 2);
    assert_eq!(&*copied.parts[0], first);
    assert_eq!(&*copied.parts[1], second);
    let joined = format!("{first}\n{second}");
    ext::call(&mut r.h, "clip", "wait_for", vec![joined.as_str().into()]).expect("joined sources");

    // Plain text on either side must still come from its own buffer range.
    let prose = text.rfind("Between.").expect("prose");
    let end = text.rfind("last line").expect("last line") + "last line".len();
    let draft = text.rfind("my draft").expect("draft");
    lua(
        &mut r.h,
        &format!(
            "ned.window.current():set_selections({{ {{mark={prose},head={}}}, {{mark={end},head={two}}}, \
             {{mark={draft},head={}}} }}, {{region='active'}})",
            prose + "Between.".len(),
            text.len()
        ),
    );
    r.h.keys("M-w");
    let copied =
        r.h.update(|cx| cx.editor().kill.current().expect("mixed copy").clone());
    assert_eq!(copied.parts.len(), 3);
    assert_eq!(&*copied.parts[0], "Between.");
    assert_eq!(&*copied.parts[1], second);
    assert_eq!(&*copied.parts[2], "my draft");
    assert_eq!(r.text(), text);
    point(&mut r.h, text.len());
    r.h.type_text("!");
    assert_eq!(r.text(), format!("{text}!"));
}

#[test]
fn a_line_of_a_markdown_answer_can_be_quoted_in_the_next_prompt() {
    let Some(mut r) = running() else { return };
    let example = "Example\n\n```rust\nfn main() {}\n```";
    r.api_prompt(example);
    r.wait_state(AgentState::Done);
    r.wait_text("You said: Example");
    let text = r.text();
    assert!(
        text.contains(&format!("\n{example}\n\n  You said: Example\n")),
        "{text}"
    );
    assert_eq!(text.matches("```").count(), 2, "only the prompt has fences");
    let start = text.rfind("fn main()").expect("the answer");
    let end = start + "fn main() {}".len();
    let b = r.thread;
    r.h.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let buffer = ed.buffers.get(b).expect("the thread");
        assert_eq!(buffer.spans().at(start).and_then(|s| s.read_only), Some(true));
    });
    select_region(&mut r.h, start, end);
    r.show();
    r.h.type_text("why?");
    assert!(r.text().ends_with("\n> fn main() {}\n\nwhy?"));
}

#[test]
fn the_section_key_opens_a_thought_and_closes_the_visible_edit_below_it() {
    use ned_core::prompt::buffer;

    let Some(mut r) = running_with("ok", &[("notes.txt", "old")]) else {
        return;
    };
    r.prompt("/script thought");
    r.wait_state(AgentState::Done);
    r.prompt("/script tool");
    r.wait_state(AgentState::Done);
    r.wait_text("✓ notes.txt  +1 -1");
    r.wait_text("  Done\n");
    let text = r.text();
    assert!(text.contains(" s\nThinking hard\n\n  Done\n"), "{text}");
    assert!(
        text.contains("-old\n") && text.contains("+new\n") && text.contains("Changed one word."),
        "{text}"
    );
    assert_eq!(text.matches("✓ notes.txt").count(), 1);
    let thought = text.find("Thought for ").expect("the thought");
    point(&mut r.h, thought);
    assert!(!r.h.screen().contains("Thinking hard"));
    r.h.keys("TAB");
    assert!(r.h.screen().contains("Thinking hard"), "{}", r.h.screen());
    r.h.keys("TAB");
    assert!(!r.h.screen().contains("Thinking hard"));
    r.h.keys("C-s").type_text("Thinking hard");
    assert!(r.h.screen().contains("Thinking hard"), "{}", r.h.screen());
    let at = text.find("Thinking hard\n").expect("thought body") + "Thinking hard".len();
    r.h.update(|cx| {
        use ned_core::edit::open_tx::{Caps, Origin};
        cx.edit_with(r.thread, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .expect("stream")
            .insert(at, "\nmore output")
            .expect("append");
    });
    wait(&mut r.h, "the growing thought", |h| {
        h.screen().contains("more output")
    });
    r.h.keys("C-g");
    assert!(!r.h.screen().contains("Thinking hard"));
    assert!(!r.h.screen().contains("more output"));
    let text = r.text();
    point(&mut r.h, text.find("✓ notes.txt").expect("the tool"));
    assert!(r.h.screen().contains("Changed one word."), "{}", r.h.screen());
    r.h.keys("TAB");
    assert!(!r.h.screen().contains("Changed one word."));
    r.h.keys("TAB");
    assert!(r.h.screen().contains("Changed one word."), "{}", r.h.screen());
    assert_eq!(r.text(), text, "folding leaves the text intact");
    point(&mut r.h, text.find("notes.txt").expect("the file") + 1);
    run(&mut r.h, "file.find_at_point");
    // A long path can leave no room for the prompt's label beside the candidate.
    let expected = ned_core::files::visit::abbreviate(&r.h.path("notes.txt"));
    wait(&mut r.h, "offered notes.txt", |h| {
        h.core()
            .read(|r| {
                let ed = r.editor();
                let id = buffer::innermost(ed, ed.focused_frame()?)?;
                Some((buffer::label(ed, id)?, buffer::input(ed, id)?))
            })
            .expect("read the prompt")
            .is_some_and(|(label, input)| label == "Find file: " && input == expected)
    });
    r.h.keys("RET");
    wait(&mut r.h, "opened notes.txt", |h| {
        h.core()
            .read(|r| r.editor().buffers.by_name("notes.txt").is_some())
            .unwrap_or(false)
    });
}

#[test]
fn a_refusal_updates_the_command_while_the_reader_and_draft_stay_put() {
    let Some(mut r) = running() else { return };
    r.prompt("/script permission");
    r.wait_state(AgentState::Blocked);
    r.wait_text("● notes.txt");
    r.type_prompt("ask again\nabout the tests");
    let before = r.text().find("/script permission").expect("the earlier line");
    point(&mut r.h, before);
    lua(&mut r.h, "ned.modal.enter('normal')");
    read_question(&mut r.h).keys("C-c C-d");
    r.wait_state(AgentState::Done);
    let text = r.text();
    assert!(text.contains("× notes.txt"), "{text}");
    assert!(
        !text.contains("◐ notes.txt") && !text.contains("● notes.txt"),
        "{text}"
    );
    assert!(text.ends_with("\nask again\nabout the tests"), "{text}");
    let b = r.thread;
    r.h.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let v = ed
            .view_showing(b)
            .and_then(|view| ed.views.get(view))
            .expect("the reader");
        assert_eq!(v.sels.primary().head, before);
    });
}

#[test]
fn step_paths_are_short_only_on_screen() {
    let Some(mut r) = running() else { return };
    let home = ned_platform::dirs::home().expect("home");
    let other = home.join("other.rs");
    let other = ned_platform::path::shown(&other);
    r.prompt(&format!("/script read-title {other}"));
    r.wait_state(AgentState::Done);
    let screen = r.h.screen();
    assert!(
        screen.contains("Read file 'main.rs' and '~/other.rs'"),
        "{screen}"
    );
    let cwd = &recorded(&r.record)[0]["cwd"];
    let file = PathBuf::from(cwd.as_str().expect("agent folder")).join("main.rs");
    assert!(
        r.text()
            .contains(&format!("Read file '{}' and '{other}'", file.display()))
    );
}

#[test]
fn a_completed_tool_can_report_a_nonzero_exit_in_its_last_output_chunk() {
    let Some(mut r) = running() else { return };
    r.prompt("/script terminal-error");
    r.wait_state(AgentState::Done);
    let text = r.text();
    assert!(text.contains("✓ Run the tests  exit 7\ntest failed\n"), "{text}");
}

#[test]
fn terminal_chunks_follow_raw_and_structured_results_on_separate_lines() {
    let Some(mut r) = running() else { return };
    r.prompt("/script counts");
    r.wait_text("Errors: 2");
    assert!(r.text().contains("Errors: 1"));
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    let text = r.text();
    assert!(text.contains("Raw\nErrors: 1\n0 warnings\n"), "{text}");
    assert!(text.contains("Structured\nErrors: 2\n0 warnings\n"), "{text}");
    assert!(!text.contains("redundant"));
}

#[test]
fn the_current_plan_and_terminal_output_keep_their_places() {
    let Some(mut r) = running() else { return };
    r.prompt("/script plan");
    r.wait_state(AgentState::Done);
    r.prompt("/script terminal-output");
    r.wait_state(AgentState::Done);
    r.prompt("/script plan");
    r.wait_state(AgentState::Done);
    r.wait_text("Fix it");
    let text = r.text();
    assert_eq!(text.matches("Read the code").count(), 1);
    assert_eq!(text.matches("The plan").count(), 1);
    assert!(!text.contains("# The plan"));
    assert!(
        text.contains("- [x] Read the code\n- [>] Write the fix"),
        "{text}"
    );
    assert!(!text.contains("Step"), "{text}");
    assert!(text.contains("The plan\n") && text.contains("Fix it"), "{text}");
    assert!(text.contains("✓ Run the tests\nline 1\nline 2\n"), "{text}");
    point(&mut r.h, text.find("Run the tests").expect("the command"));
    assert!(!r.h.screen().contains("line 2"));
    r.h.keys("TAB");
    assert!(r.h.screen().contains("line 2"), "{}", r.h.screen());
    point(&mut r.h, text.find("line 2").expect("inside output"));
    r.h.keys("TAB");
    assert!(!r.h.screen().contains("line 2"));
    r.h.keys("TAB");
    assert!(r.h.screen().contains("line 2"));
    run(&mut r.h, "fold.close_all");
    assert!(!r.h.screen().contains("line 2"));
    run(&mut r.h, "fold.open_all");
    assert!(r.h.screen().contains("line 2"));
}

#[test]
fn reused_ids_keep_each_turn_and_its_line_endings_separate() {
    let Some(mut r) = running() else { return };
    r.prompt("/script cancel-output");
    r.wait_text("\nbefore\n");
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    for script in ["text", "text", "tool", "split-lines", "terminal-output"] {
        r.prompt(&format!("/script {script}"));
        r.wait_state(AgentState::Done);
    }
    r.wait_text("✓ notes.txt  +1 -1");
    r.wait_text("def\\u{d}");
    let text = r.text();
    assert!(text.contains("○ Tool call\nbefore\nafter\\u{d}\n"), "{text}");
    assert_eq!(
        text.matches("\n/script text\n\n  Hello, world\n").count(),
        2,
        "{text}"
    );
    assert!(
        text.contains("✓ notes.txt  +1 -1\n@@ -1,1 +1,1 @@\n-old\n\\ No newline at end of file\n+new"),
        "{text}"
    );
    let rendered = "abc def\\u{d}";
    let start = text.find(rendered).expect("Markdown joins the soft break");
    assert!(text.contains(" s\n\nThinking hard\n"), "{text}");
    point(&mut r.h, text.find("Thought for ").expect("the thought"));
    assert!(!r.h.screen().contains("Thinking hard"));
    r.h.keys("TAB");
    assert!(r.h.screen().contains("Thinking hard"), "{}", r.h.screen());
    assert!(
        text.contains("✓ Run the tests\none\ntwo\\u{d}three\\u{d}\n"),
        "{text}"
    );
    assert!(text.contains("✓ Run the tests\nline 1\nline 2\n"), "{text}");
    select_region(&mut r.h, start, start + rendered.len());
    r.show();
    assert!(r.text().ends_with("> abc\n> def\\u{d}\n\n"));
}

#[test]
fn a_burst_of_ten_thousand_chunks_keeps_the_prompt_editable_at_the_end() {
    let Some(mut r) = running() else { return };
    let padding = "x".repeat(194);
    r.prompt(&format!("/script flood {padding}"));
    r.h.type_text("next");
    r.wait_state(AgentState::Done);
    r.h.type_text(" turn");
    r.wait_text(&format!("9999,{padding}"));
    let text = r.text();
    assert!(text.contains(&format!("\n  0,{padding}\n  1,{padding}\n")));
    assert!(text.contains(&format!("9998,{padding}\n  9999,{padding}\n")));
    assert!(text.ends_with("\n\nnext turn"));
    assert_eq!(text.matches(padding.as_str()).count(), 10_001);
    let rows = r.h.update(|cx| {
        let ed = cx.editor();
        ed.views[ed.view_showing(r.thread).expect("thread window")]
            .layout
            .rows()
    });
    let row = r.h.snapshot().frames[0]
        .views
        .iter()
        .find_map(|view| match &view.content {
            ned_display::ViewContent::Text(body) if body.buffer == r.thread => {
                body.cursors.iter().find(|c| c.primary).map(|c| c.row)
            }
            _ => None,
        })
        .expect("prompt cursor");
    // The working line above the prompt disappears at the end of the turn.
    assert!(row + 2 >= rows, "prompt on row {row} of {rows}");
}

#[test]
fn a_status_report_renders_but_quoting_the_whole_answer_keeps_its_source() {
    let Some(mut r) = running() else { return };
    let status = "**Model:** astra  \n*Effort:* `high`  \n[Help](https://example.org)";
    r.prompt(status);
    r.wait_state(AgentState::Done);
    r.wait_text("You said: Model: astra\n");
    let text = r.text();
    let start = text.find("You said:").expect("the answer");
    assert_eq!(
        text[start..].trim_end(),
        "You said: Model: astra\n  Effort: high\n  Help"
    );
    let end = text.trim_end().len();
    let b = r.thread;
    r.h.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let buf = ed.buffers.get(b).expect("thread");
        let filter = ned_text::DecorFilter::default();
        let band = |at| buf.decor().query(at..at, &filter).find_map(|(_, _, d)| match &d.kind {
            ned_text::DecorKind::LineBand { face } => Some(*face),
            _ => None,
        });
        let request = band(1).expect("request background");
        assert_eq!(band(text.len()), Some(request));
        assert!(buf.decor().query(start..end, &filter).any(|(range, _, d)| {
            matches!(&d.kind, ned_text::DecorKind::Button { command, .. } if &**command == "markdown.open_link")
                && &text[range] == "Help"
        }));
    });
    lua(
        &mut r.h,
        &format!(
            "ned.window.current():set_selections({{ {{ mark = {start}, head = {end} }} }}, {{ region = 'active' }})"
        ),
    );
    r.show();
    let source = format!("You said: {status}");
    assert!(r.text().ends_with(&ned_agents::composer::quote(&source)));
    r.insert_in_scratch(&source);
}

#[test]
fn a_streamed_report_keeps_rules_reference_links_and_heading_numbers() {
    let mut whole = String::new();
    for script in ["/script report", "/script report stream"] {
        let Some(mut r) = running() else { return };
        r.prompt(script);
        if script.ends_with("stream") {
            r.wait_text("Initial.");
            run(&mut r.h, "agents.cancel");
        }
        r.wait_state(AgentState::Done);
        r.wait_text("Latest.");
        r.wait_text("See docs and Next.");
        let text = r.text();
        let (_, report) = text.split_once(script).expect("request");
        let (report, _) = report.split_once("Latest.").expect("end of report");
        assert!(report.contains("Do not deploy."), "{report}");
        if whole.is_empty() {
            whole = report.to_owned();
        } else {
            assert_eq!(report, whole);
        }
        point(&mut r.h, text.find("Next.").expect("heading link") + 1);
        r.h.keys("RET");
        let second = text.rfind("Results").expect("second heading");
        let line = text[..second].rfind('\n').expect("heading line") + 1;
        wait(&mut r.h, "second heading", |h| {
            h.core()
                .read(|rdr| {
                    let ed = rdr.editor();
                    ed.view_showing(r.thread)
                        .is_some_and(|view| ed.views[view].sels.primary().head == line)
                })
                .unwrap_or(false)
        });
    }
}

#[test]
fn a_streamed_destination_updates_the_link_under_an_unchanged_label() {
    let Some(mut r) = running_with("ok", &[("notes.txt", "old"), ("notes.txt.bak", "new")]) else {
        return;
    };
    r.prompt("/script reference");
    r.wait_text("  Open\n");
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    r.h.settle();
    visit_from_thread(&mut r, "Open", "notes.txt.bak", 0);
}

#[test]
fn a_selection_inside_a_long_code_token_survives_narrowing_and_widening() {
    use ned_app::headless::harness::CELL;
    use ned_display::UiMsg;

    let Some(mut r) = running() else { return };
    let value = "0123456789abcdef".repeat(4);
    r.prompt(&format!("Token\n\n```\n{value}\n```"));
    r.wait_state(AgentState::Done);
    r.wait_text("You said: Token");
    let start = r.text().rfind(&value).expect("wide token");
    select_region(&mut r.h, start + 32, start + 40);
    let frame = r.h.update(|cx| cx.editor().focused_frame().expect("frame"));
    for cols in [26, 80] {
        r.h.send(UiMsg::Resize {
            frame,
            size_px: (cols * u32::from(CELL.0), 24 * u32::from(CELL.1)),
            scale: 1.0,
        })
        .settle();
        let text = r.text();
        let (_, answer) = text.split_once("You said:").expect("answer");
        assert_eq!(answer.contains(&value), cols == 80, "{answer}");
        r.h.update(|cx| {
            let ed = cx.editor();
            ed.flush(r.thread);
            let view = ed.view_showing(r.thread).expect("thread");
            assert_eq!(
                ned_core::prompt::region_text(ed, view).as_deref(),
                Some(&value[32..40])
            );
        });
    }
}

#[test]
fn a_cursor_and_both_selection_edges_follow_a_code_tab_across_reflow() {
    use ned_app::headless::harness::CELL;
    use ned_display::UiMsg;

    let Some(mut r) = running() else { return };
    let code = format!("alpha\tbeta {}", "0123456789".repeat(4));
    r.api_prompt(&format!("Token\n\n```\n{code}\n```"));
    r.wait_state(AgentState::Done);
    r.wait_text(&format!("    {code}\n"));
    let frame = r.h.update(|cx| cx.editor().focused_frame().expect("frame"));
    for expected in [None, Some("alpha\t"), Some("beta")] {
        let text = r.text();
        let beta = text.rfind("beta").expect("wide code");
        match expected {
            None => point(&mut r.h, beta),
            Some("beta") => select_region(&mut r.h, beta + "beta".len(), beta),
            Some(_) => select_region(&mut r.h, text.rfind("alpha").expect("start"), beta),
        }
        for cols in [26, 80] {
            r.h.send(UiMsg::Resize {
                frame,
                size_px: (cols * u32::from(CELL.0), 24 * u32::from(CELL.1)),
                scale: 1.0,
            })
            .settle();
            let text = r.text();
            let (_, answer) = text.split_once("You said:").expect("answer");
            assert_eq!(answer.contains("alpha\tbeta"), cols == 80, "{answer}");
            r.h.update(|cx| {
                let ed = cx.editor();
                ed.flush(r.thread);
                let view = ed.view_showing(r.thread).expect("thread");
                assert_eq!(
                    ed.views[view].sels.primary().head,
                    text.rfind("beta").expect("beta")
                );
                if expected.is_some() {
                    assert_eq!(ned_core::prompt::region_text(ed, view).as_deref(), expected);
                }
            });
        }
    }
}

#[test]
fn both_terminal_commands_send_the_original_code_after_a_split() {
    use ned_core::shell::ShellKind;
    use ned_platform::test_tools;
    use ned_term::manager::{self, TermKind, TermSpec};

    let Some(mut r) = running() else { return };
    let command = "cp 'my important file' 'backup with this longer filename.txt'";
    r.prompt(&format!("Command\n\n```sh\n{command}\n```"));
    r.wait_state(AgentState::Done);
    r.wait_text(&format!("    {command}\n"));
    r.h.keys("C-x 3").settle();
    let text = r.text();
    let start = text.rfind("cp '").expect("command");
    let start = text[..start].rfind('\n').expect("left margin") + 1;
    let end = text.rfind("filename.txt'").expect("last row") + "filename.txt'".len();
    assert!(text[start..end].contains('\n'));

    // Record the external terminal's input without evaluating it.
    lua(
        &mut r.h,
        &format!(
            r#"
        ned.opt.terminal.external = {{ send = {{ {}, "-c", "cat > sent" }} }}
        ned.opt.terminal.target = "external"
        ned.keymap.set("global", "<f6>", "terminal.send_region")
        ned.keymap.set("global", "<f7>", "terminal.send")
    "#,
            quoted(&test_tools::posix_sh().to_string_lossy())
        ),
    );
    select_region(&mut r.h, start, end);
    r.h.keys("<f6>");
    wait(&mut r.h, "one command sent", |h| {
        h.echo().as_deref() == Some("Sent 1 line to external")
    });
    let sent = r.h.fixture().read("sent").expect("command line");
    let clear = r#"printf "\033[H\033[22J\033[2J""#;
    let expected = ShellKind::Posix.quote(&format!("{clear}\n{command}\n"));
    assert!(sent.ends_with(&format!(" && eval {expected}")), "{sent}");

    if ext::call(&mut r.h, "term", "engine", vec![])
        .expect("engine")
        .as_str()
        != Some("ghostty")
    {
        return;
    }
    let recorder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/scenarios/agents/agent");
    let mut argv = test_tools::stand_in(&recorder);
    argv.push(r.h.path("keys").into_os_string());
    let spec = TermSpec {
        name: "recorder".into(),
        kind: TermKind::Command,
        argv,
        cwd: r.h.fixture().dir().to_owned(),
        env: vec![],
        placement: Placement::Hidden,
        state: ned_display::TermState::Char,
        follow: false,
    };
    let term = r.h.update(|cx| {
        let b = manager::spawn(cx, spec).expect("recorder");
        manager::terminal(cx.editor(), b).expect("terminal")
    });
    wait(&mut r.h, "recorder ready", |_| {
        term.modes().load().bracketed_paste
    });
    select_region(&mut r.h, start, end);
    r.h.keys("<f7>");
    let expected = format!("\x1b[200~{command}\x1b[201~");
    wait(&mut r.h, "original paste", |h| {
        h.fixture().read("keys").as_ref() == Some(&expected)
    });
}

#[test]
fn hidden_answers_refit_and_copy_preserves_code_across_wraps() {
    let Some(mut r) = running() else { return };
    let sentence = "You said: The tests for the release passed but the migration failed.";
    let command = "cp 'my important file' 'backup with this longer filename.txt'";
    let code = "def f(x):\n\tif x:\n        return 1\n\nprint(f(2))";
    lua(
        &mut r.h,
        "ned.window.current():set_buffer(ned.buffer.get('scratch'))",
    );
    r.api_prompt(concat!(
        "The tests for the release passed but the migration failed.\n\n",
        "```sh\ncp 'my important file' 'backup with this longer filename.txt'\n```\n\n",
        "```python\ndef f(x):\n\tif x:\n        return 1\n\nprint(f(2))\n```"
    ));
    r.wait_state(AgentState::Done);
    r.wait_text(sentence);
    r.h.keys("C-x 3");
    r.show();
    let name = r.name();
    let narrow = |h: &Harness| {
        h.buffer(&name)
            .split_once("You said:")
            .is_some_and(|(_, reply)| reply.contains("failed.") && !reply.contains(command))
    };
    wait(&mut r.h, "hidden answer fitted to split", narrow);
    let text = r.text();
    let (_, answer) = text.split_once("You said:").expect("answer");
    assert!(
        answer
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .starts_with(sentence.strip_prefix("You said: ").expect("answer prefix"))
    );
    for (first, last, expected) in [("cp '", "filename.txt'", command), ("def f", "print(f(2))", code)] {
        let at = text.rfind(first).expect("first row");
        let start = text[..at].rfind('\n').expect("left margin") + 1;
        let end = text.rfind(last).expect("last row") + last.len();
        select_region(&mut r.h, start, end);
        let view = r.h.update(|cx| {
            use ned_agents::context::{self, Context};
            let ed = cx.editor();
            ed.flush(r.thread);
            let view = ed.view_showing(r.thread).expect("thread window");
            assert_eq!(ned_core::prompt::region_text(ed, view).as_deref(), Some(expected));
            let ctx = context::gather(ed, view, r.thread, None, true).expect("context");
            assert!(matches!(ctx, Context::Unsaved { text, .. } if text == expected));
            view
        });
        let b = r.thread;
        let sent = r.h.run("terminal selection", move |core| async move {
            ned_term::copy::selection_text(&core, b, view, Some(start..end), &CancelToken::never())
                .await
                .expect("terminal text")
        });
        assert_eq!(sent.as_deref(), Some(expected));
        r.h.keys("M-w");
        let copied =
            r.h.update(|cx| cx.editor().kill.current().map(|entry| entry.joined()));
        assert_eq!(copied.as_deref(), Some(expected));
    }
    r.h.keys("C-x 1");
    r.wait_text(sentence);
    let start = r.text().rfind("migration").expect("selected word");
    select_region(&mut r.h, start, start + "migration".len());
    let (view, top) = r.h.update(|cx| {
        let ed = cx.editor();
        ed.flush(r.thread);
        let view = ed.view_showing(r.thread).expect("thread window");
        (view, ed.views[view].layout.top().block)
    });
    r.h.keys("C-x 3");
    wait(&mut r.h, "old answer fitted to split", narrow);
    r.h.update(|cx| {
        let ed = cx.editor();
        ed.flush(r.thread);
        assert_eq!(ed.views[view].layout.top().block, top);
        assert_eq!(
            ned_core::prompt::region_text(ed, view).as_deref(),
            Some("migration")
        );
    });
}

#[test]
fn a_run_of_completed_commands_opens_in_two_steps() {
    let Some(mut r) = running() else { return };
    r.prompt("/script steps");
    r.wait_state(AgentState::Done);
    r.wait_text("All checked.");
    let text = r.text();
    point(&mut r.h, text.find("4 steps").expect("summary"));
    assert!(!r.h.screen().contains("step 4"));
    r.h.keys("TAB");
    let screen = r.h.screen();
    assert!(screen.contains("step 4") && screen.contains('…'), "{screen}");
    assert!(!screen.contains("end-of-command") && !screen.contains("result"));
    point(&mut r.h, text.find("check very-long-path").expect("command"));
    r.h.keys("TAB");
    let screen = r.h.screen();
    assert!(
        screen.contains("result") && screen.contains("command"),
        "{screen}"
    );
    assert_eq!(r.text(), text);
}

#[test]
fn an_unfinished_fence_shows_its_code_and_keeps_the_preceding_blocks() {
    let Some(mut r) = running() else { return };
    r.prompt("/script fence");
    r.wait_text("fn before() {}");
    let before = r.text();
    assert!(
        before.contains("Stable \u{fffd}") && !before.contains("# Summary"),
        "{before}"
    );
    assert!(!before.contains("```") && !before.contains('\x1b'));
    let start = before.find("Stable").expect("first paragraph");
    point(&mut r.h, start);
    run(&mut r.h, "agents.cancel");
    r.wait_text("Finished");
    let after = r.text();
    let end = before.find("fn before() {}").expect("code");
    assert!(after.starts_with(&before[..end]));
    assert!(
        after.contains("fn after() {}") && !after.contains("```") && !after.contains("**"),
        "{after}"
    );
    assert_eq!(after.matches("Stable").count(), 1);
}

#[test]
fn permission_and_attachment_rows_leave_draft_undo_and_redo_alone() {
    let Some(mut r) = running_with("dotted-id", &[("a.txt", "one\ntwo\n")]) else {
        return;
    };
    r.prompt("/script permission-then-cancel");
    r.wait_text("Codex asks: Edit (t1)");
    r.type_prompt("keep\nthis paragraph");
    r.h.keys("C-c C-k");
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    run(&mut r.h, "undo.undo");
    assert!(r.text().ends_with("\nkeep\nthis paragraph"));
    assert!(!r.text().contains("asks:"));
    with_first_line(&mut r.h, "a.txt", "agents.send");
    r.wait_text("Attached: @a.txt#L1");
    r.show();
    run(&mut r.h, "undo.redo");
    assert!(r.text().ends_with("Attached: @a.txt#L1\n"), "{}", r.text());

    let mut doc = capture(&r.h);
    let entry = doc
        .buffers
        .iter_mut()
        .find(|b| b.kind == "agent")
        .expect("thread");
    assert_eq!(entry.data["sessionId"], "fake-session-1.test");
    assert_eq!(entry.data["stopped"], false);
    entry.data["sessionId"] = json!("broken\nid");
    let name = entry.name.clone();
    drop(r);
    let mut h = harness(&[]).expect("next editor");
    restore_doc(&mut h, &doc);
    assert!(acp(&h).is_none());
    let stopped = capture(&h);
    let saved = stopped.buffers.iter().find(|b| b.kind == "agent").expect("draft");
    assert_eq!(saved.data["stopped"], true);
    run(&mut h, "window.quit");
    assert!(h.buffer(&name).ends_with("Attached: @a.txt#L1\n"));
}

#[test]
fn a_cancelled_queue_keeps_its_attachment_through_history_and_retry() {
    let files = [("a.txt", "one\n"), ("b.txt", "two\n"), ("c.txt", "new\n")];
    let Some(mut r) = running_with("ok", &files) else {
        return;
    };
    r.prompt("/script permission-then-cancel");
    r.wait_text("Codex asks: Edit (t1)");
    with_first_line(&mut r.h, "a.txt", "agents.send");
    r.wait_text("Attached: @a.txt#L1");
    r.show();
    r.prompt("explain");
    r.h.type_text("later");
    run(&mut r.h, "agents.cancel");
    r.wait_state(AgentState::Done);
    with_first_line(&mut r.h, "b.txt", "agents.send");
    r.show();
    r.h.keys("M-p");
    assert!(r.text().ends_with("Attached: @a.txt#L1\nexplain"));
    run(&mut r.h, "undo.undo");
    assert!(r.text().ends_with("Attached: @b.txt#L1\nlater"));
    run(&mut r.h, "undo.redo");
    assert!(r.text().ends_with("Attached: @a.txt#L1\nexplain"));
    with_first_line(&mut r.h, "c.txt", "agents.send");
    r.show();
    r.h.type_text(" more");
    run(&mut r.h, "composer.next");
    assert!(r.text().ends_with("Attached: @b.txt#L1\nlater"));
    let doc = capture(&r.h);
    let entry = doc.buffers.iter().find(|b| b.kind == "agent").expect("thread");
    assert_eq!(entry.data["draft"], "later");
    assert_eq!(entry.data["recovered"][0]["draft"], "explain more");
    assert_eq!(
        entry.data["recovered"][0]["attached"].as_array().map(Vec::len),
        Some(2)
    );
    run(&mut r.h, "composer.previous");
    assert!(r.text().ends_with("Attached: @a.txt#L1, @c.txt#L1\nexplain more"));
    let id = r.session.id;
    r.h.update(|cx| hub::kill(cx, id)).expect("stopped");
    wait(&mut r.h, "stopped", |h| acp(h).is_none());
    run(&mut r.h, "agents.acp_retry");
    r.wait_state(AgentState::Idle);
    r.h.keys("C-c C-c");
    let sent = r.wait_prompts(1);
    assert_eq!(sent[0][0]["resource"]["text"], "one\n");
    assert_eq!(sent[0][1]["resource"]["text"], "new\n");
    assert_eq!(sent[0][2]["text"], "explain more");
    assert!(r.text().ends_with("Attached: @b.txt#L1\nlater"));
    r.wait_state(AgentState::Done);
    r.h.advance(Duration::from_millis(500)).keys("C-c C-c");
    let sent = r.wait_prompts(2);
    assert_eq!(sent[1][0]["resource"]["text"], "two\n");
    assert_eq!(sent[1][1]["text"], "later");
}
