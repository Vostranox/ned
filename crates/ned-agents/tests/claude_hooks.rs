// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Answering the prompt hook lets Claude start editing, so the checkpoint must be ready first.
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for the services runtime, never on the core"
)]

mod claude {
    mod hooks {
        use std::path::{Path, PathBuf};

        use ned_agents::claude::hooks::METHOD;
        use ned_agents::hub;
        use ned_agents::session::{AgentState, StateSource};
        use ned_api::methods::{from_json, to_json};
        use ned_app::headless::{Harness, HarnessOpts, ext};
        use ned_base::SessionId;
        use ned_core::value::Value;
        use serde_json::{Value as Json, json};

        fn harness() -> Harness {
            Harness::new(HarnessOpts {
                services: ext::services("integration"),
                files: vec![("hello.py".to_owned(), "x = 1\n".to_owned())],
                ..HarnessOpts::default()
            })
            .expect("a harness")
        }

        fn client(h: &mut Harness) -> Value {
            ext::api::call(h, "start", Vec::new()).expect("the API server starts");
            ext::api::call(h, "client", Vec::new()).expect("a client")
        }

        fn hook(h: &mut Harness, client: &Value, event: &str, payload: &Json) -> Json {
            let params = json!({ "agent": "claude", "event": event, "payload": payload });
            let args = vec![client.clone(), Value::from(METHOD), from_json(&params)];
            let answer = ext::api::call(h, "call", args).unwrap_or_else(|e| panic!("{event} is served: {e}"));
            to_json(&answer)
        }

        fn payload(session: &str, cwd: &Path, event: &str, extra: &Json) -> Json {
            let mut p = json!({
                "session_id": session,
                "transcript_path": format!("/claude/projects/x/{session}.jsonl"),
                "cwd": cwd,
                "hook_event_name": event,
                "permission_mode": "default",
            });
            if let (Json::Object(p), Json::Object(extra)) = (&mut p, extra) {
                p.extend(extra.clone());
            }
            p
        }

        fn session(h: &mut Harness, native: &str) -> Option<SessionId> {
            h.update(|cx| hub::find_native(cx.editor(), "claude", native))
        }

        fn state(
            h: &mut Harness,
            id: SessionId,
        ) -> Option<(AgentState, Option<String>, Option<StateSource>)> {
            h.update(|cx| {
                hub::session(cx.editor(), id).map(|s| (s.state, s.reason.map(|r| r.to_string()), s.source))
            })
        }

        fn git(h: &mut Harness, dir: &Path, args: &[&str]) -> String {
            let mut call = vec![Value::from(dir.to_string_lossy().as_ref())];
            call.extend(args.iter().map(|a| Value::from(*a)));
            let Value::Map(out) = ext::git::call(h, "git", call).expect("git runs") else {
                panic!("a result table");
            };
            assert_eq!(out.get("code"), Some(&Value::Int(0)), "git {args:?}: {out:?}");
            match out.get("stdout") {
                Some(Value::Str(text)) => text.to_string(),
                _ => String::new(),
            }
        }

        fn repository(h: &mut Harness) -> PathBuf {
            let dir = h.fixture().dir().join("repo");
            std::fs::create_dir_all(&dir).expect("a directory");
            let root = std::fs::canonicalize(dir).expect("canonical");
            git(h, &root, &["init", "-q", "-b", "main"]);
            std::fs::write(root.join("main.rs"), "fn main() {}\n").expect("a file");
            git(h, &root, &["add", "-A"]);
            git(h, &root, &["commit", "-q", "-m", "Files"]);
            root
        }

        #[test]
        fn the_prompt_is_answered_once_the_turns_checkpoint_is_taken() {
            let mut h = harness();
            let client = client(&mut h);
            let repo = repository(&mut h);
            hook(
                &mut h,
                &client,
                "SessionStart",
                &payload("s-turn", &repo, "SessionStart", &json!({ "source": "startup" })),
            );
            let id = session(&mut h, "s-turn").expect("the session");
            std::fs::write(repo.join("main.rs"), "fn main() { run(); }\n").expect("an edit");
            let prompt = json!({ "prompt": "@main.rs please fix the bug" });
            let answer = hook(
                &mut h,
                &client,
                "UserPromptSubmit",
                &payload("s-turn", &repo, "UserPromptSubmit", &prompt),
            );
            assert_eq!(answer, json!({}));
            let checkpoints = h.update(|cx| hub::session(cx.editor(), id).map(|s| s.checkpoints.len()));
            assert_eq!(checkpoints, Some(1), "the checkpoint was taken before the answer");
            assert_eq!(state(&mut h, id).map(|s| s.0), Some(AgentState::Working));
            let refs = git(
                &mut h,
                &repo,
                &[
                    "for-each-ref",
                    "--format=%(refname) %(subject)",
                    "refs/ned/checkpoints",
                ],
            );
            assert!(
                refs.contains("s-turn") && refs.contains("please fix the bug"),
                "{refs}"
            );
        }

        fn relocate(value: &mut Json, project: &str, dir: &str) {
            match value {
                Json::String(text) => *text = text.replace(project, dir),
                Json::Array(items) => items.iter_mut().for_each(|v| relocate(v, project, dir)),
                Json::Object(fields) => fields.values_mut().for_each(|v| relocate(v, project, dir)),
                _ => {}
            }
        }

        /// Hook inputs captured from Claude Code 2.1.296.
        fn captured(run: &str, dir: &Path) -> Vec<(String, Json)> {
            let file = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/data/oracles/ide/runs")
                .join(run)
                .join("hooks.jsonl");
            let text = std::fs::read_to_string(file).expect("the capture");
            text.lines()
                .map(|line| {
                    let frame: Json = serde_json::from_str(line).expect("a frame");
                    let project = frame["cwd"].as_str().expect("its directory").to_owned();
                    let mut stdin = frame["stdin"].clone();
                    relocate(&mut stdin, &project, &ned_platform::path::shown(dir));
                    let event = frame["stdin"]["hook_event_name"]
                        .as_str()
                        .expect("its event")
                        .to_owned();
                    (event, stdin)
                })
                .collect()
        }

        #[test]
        fn a_captured_run_records_its_session_blocks_it_and_ends_it() {
            let mut h = harness();
            let client = client(&mut h);
            let dir = h.fixture().dir().to_path_buf();
            let mut id = None;
            for (event, input) in captured("r8", &dir) {
                assert_eq!(hook(&mut h, &client, &event, &input), json!({}), "{event}");
                let native = input["session_id"].as_str().expect("its session");
                id = id.or_else(|| session(&mut h, native));
                let id = id.expect("the first hook records the session");
                match event.as_str() {
                    "SessionStart" => assert_eq!(state(&mut h, id).map(|s| s.0), Some(AgentState::Idle)),
                    "UserPromptSubmit" => {
                        assert_eq!(state(&mut h, id).map(|s| s.0), Some(AgentState::Working));
                    }
                    "PermissionRequest" => assert_eq!(
                        state(&mut h, id).map(|s| (s.0, s.1)),
                        Some((AgentState::Blocked, Some("Edit hello.py".to_owned())))
                    ),
                    "SessionEnd" => assert_eq!(state(&mut h, id), None, "it ended"),
                    _ => {}
                }
            }
        }
    }
}
