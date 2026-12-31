// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

mod prompt {
    use std::future::Future;
    use std::pin::{Pin, pin};
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};

    use ned_base::{CancelToken, InputSeq};
    use ned_core::command::dispatch::Dispatcher;
    use ned_core::command::{ArgSpec, ArgValue, CmdError, Initial};
    use ned_core::prompt::buffer::{abort_innermost, set_input};
    use ned_core::prompt::{self, Asker};
    use ned_display::{InputEvent, InputOrigin, KeyInput, KeyboardOpts, chord_of};
    use ned_store::HistoryValue;
    use tokio::task::LocalSet;

    use super::common::{TestCore, innermost, update};

    #[test]
    #[allow(clippy::disallowed_methods, reason = "fixture and restart on the test thread")]
    fn the_first_prompt_after_restart_keeps_startup_deletions_and_older_duplicates() {
        use ned_core::prompt::history;
        use std::time::Duration;
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("early-history-{}", std::process::id()));
        let t = TestCore::with_state(&dir);
        let store = &t.core.services().store;
        for value in ["a", "b", "a"] {
            update(&t, |cx| history::add(cx, "search", value));
        }
        t.rt.block_on(store.flush(Duration::from_secs(5)));
        let t = TestCore::with_state(&dir);
        let store = &t.core.services().store;
        store.history_remove("search", "b");
        t.rt.block_on(store.load_all());
        let entries = |t: &TestCore| update(t, |cx| history::entries(cx, "search"));
        assert_eq!(entries(&t), [Arc::from("a"), Arc::from("a")]);
        for i in 0..300 {
            let v = format!("temporary{i}");
            store.history_add("other", HistoryValue::now(&v));
            store.history_remove("other", &v);
        }
        t.rt.block_on(store.flush(Duration::from_secs(5)));
        let again = TestCore::with_state(&dir);
        again.rt.block_on(again.core.services().store.load_all());
        assert_eq!(entries(&again), entries(&t));
        std::fs::remove_dir_all(dir).expect("clean up");
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "corrupt a private prompt history between sessions"
    )]
    fn the_prompt_recovers_a_complete_last_entry_and_skips_an_invalid_date() {
        use ned_core::prompt::history;
        use std::time::Duration;
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("history-recovery-{}", std::process::id()));
        let path = dir.join("history.jsonl");
        let text = r#"{"format":"ned.history","version":1}
{"h":"search","v":"first","t":1}
{"h":"search","v":"bad","t":18446744073709551615}
{"h":"search","v":"last","t":2}"#;
        ned_store::atomic::write_state(&path, text.as_bytes()).expect("history");
        let open = || {
            let t = TestCore::with_state(&dir);
            t.rt.block_on(t.core.services().store.load_all());
            t
        };
        let t = open();
        update(&t, |cx| history::add(cx, "search", "next"));
        t.rt.block_on(t.core.services().store.flush(Duration::from_secs(5)));
        let entries = |t: &TestCore| update(t, |cx| history::entries(cx, "search"));
        assert_eq!(
            entries(&t),
            [Arc::from("next"), Arc::from("last"), Arc::from("first")]
        );
        assert_eq!(entries(&open()), entries(&t));
        std::fs::remove_dir_all(dir).expect("clean up");
    }

    fn poll<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
        f.poll(&mut Context::from_waker(Waker::noop()))
    }

    fn key(spec: &str) -> InputEvent {
        let key = KeyInput::try_spec(spec).expect("a valid key").remove(0);
        let chord = chord_of(&key, &KeyboardOpts::default()).expect("a chord");
        InputEvent::Key {
            seq: InputSeq(1),
            key,
            chord,
            interrupt: None,
            bypassed: false,
            origin: InputOrigin::Interactive,
        }
    }

    fn type_input(t: &TestCore, input: &str) {
        update(t, |cx| {
            let id = innermost(cx.editor()).expect("a prompt");
            set_input(cx, id, input).expect("typed");
        });
    }

    fn focused_asker(t: &TestCore) -> Asker {
        t.core
            .read(|r| Asker::focused(r.editor(), CancelToken::detached()))
            .expect("free")
            .expect("an asker")
    }

    #[test]
    fn a_cancelled_asker_closes_its_prompt() {
        let t = TestCore::new();
        let token = CancelToken::detached();
        let asker = t
            .core
            .read(|r| Asker::focused(r.editor(), token.clone()))
            .expect("free")
            .expect("an asker");
        let spec = ArgSpec::Text {
            prompt: Arc::from("Name: "),
            history: Some(Arc::from("test-names")),
            initial: Initial::Empty,
        };
        let mut asked = pin!(prompt::ask(&t.core, asker, &spec, None));
        assert!(poll(asked.as_mut()).is_pending());
        token.cancel();
        assert!(matches!(
            poll(asked.as_mut()),
            Poll::Ready(Err(CmdError::Cancelled))
        ));
        let left = t
            .core
            .read(|r| (r.editor().prompts.len(), r.editor().views.len()))
            .expect("free");
        assert_eq!(left, (0, 1), "the prompt and its view went");
    }

    #[test]
    fn an_aborted_must_exist_prompt_quits_although_its_check_found_the_file() {
        let t = TestCore::new();
        let spec = ArgSpec::File {
            prompt: Arc::from("File: "),
            must_exist: true,
            dir_only: false,
        };
        let asker = focused_asker(&t);
        let local = LocalSet::new();
        let result = local.block_on(&t.rt, async {
            let mut asked = Box::pin(prompt::ask(&t.core, asker, &spec, None));
            assert!(poll(asked.as_mut()).is_pending());
            type_input(&t, "/");
            let mut keys = Dispatcher::new();
            keys.input(&t.core, key("RET"));
            assert!(
                update(&t, abort_innermost),
                "C-g closed the prompt while its check ran"
            );
            tokio::time::timeout(std::time::Duration::from_secs(5), asked)
                .await
                .expect("an answer")
        });
        assert!(matches!(result, Err(CmdError::Quit)), "{result:?}");
    }

    #[test]
    fn only_the_latest_file_check_can_answer_or_record_history() {
        use ned_core::prompt::history;
        use ned_platform::path::shown;

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let second = root.join("src");
        for first in [root.to_path_buf(), root.join("missing-directory")] {
            let t = TestCore::new();
            let spec = ArgSpec::File {
                prompt: Arc::from("Directory: "),
                must_exist: true,
                dir_only: true,
            };
            let mut keys = Dispatcher::new();
            let result = LocalSet::new().block_on(&t.rt, async {
                let mut asked = pin!(prompt::ask(&t.core, focused_asker(&t), &spec, None));
                assert!(poll(asked.as_mut()).is_pending());
                // Both submissions reach the asker before it can finish the first check.
                type_input(&t, &shown(&first));
                keys.input(&t.core, key("RET"));
                type_input(&t, &shown(&second));
                keys.input(&t.core, key("RET"));
                tokio::time::timeout(std::time::Duration::from_secs(5), asked)
                    .await
                    .expect("an answer")
                    .expect("existing directory")
            });
            assert_eq!(result, ArgValue::Path(second.clone()));
            assert_eq!(
                update(&t, |cx| history::entries(cx, history::FILES)),
                [Arc::from(shown(&second).as_ref())]
            );
        }
    }
}
