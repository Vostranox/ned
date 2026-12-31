// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

mod prompt {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use futures_util::future::LocalBoxFuture;
    use ned_base::{InputSeq, InvocationId, PromptId};
    use ned_core::AsyncCx;
    use ned_core::command::dispatch::{Dispatcher, InvocationObserver};
    use ned_core::command::{
        ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation, SourceSpec,
    };
    use ned_core::cx::Cx;
    use ned_core::keymap::Binding;
    use ned_core::prompt::PromptCompleter;
    use ned_core::prompt::buffer::{self, accept, set_input};
    use ned_core::prompt::launch::Carry;
    use ned_core::registry::{OwnerClass, Registrar};
    use ned_display::{InputEvent, InputOrigin, KeyInput, KeyboardOpts, chord_of};
    use tokio::task::LocalSet;

    use super::common::{TestCore, innermost, update};

    thread_local! {
        static ANSWERS: RefCell<Vec<ArgValue>> = const { RefCell::new(Vec::new()) };
        static EVENTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        /// What the observers saw: begin or end, the invocation, the depth, and whether it ended Ok.
        static SEEN: RefCell<Vec<(bool, InvocationId, usize, bool)>> = const { RefCell::new(Vec::new()) };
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

    fn record(_core: AsyncCx, _inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            ANSWERS.with(|a| a.borrow_mut().extend(args.get(0).cloned()));
            Ok(())
        })
    }

    struct Recorder;

    fn label_of(cx: &mut Cx<'_>, prompt: PromptId) -> String {
        buffer::label(cx.editor(), prompt).unwrap_or_default()
    }

    impl PromptCompleter for Recorder {
        fn attach(&self, cx: &mut Cx<'_>, prompt: PromptId, _spec: &ArgSpec) -> Result<(), CmdError> {
            let carry = buffer::take_carry(cx.editor(), prompt);
            let label = label_of(cx, prompt);
            let carried = match carry {
                Some((_, Carry::Input)) => " carrying the input",
                Some((_, Carry::Text(_))) => " carrying a text",
                None => "",
            };
            EVENTS.with(|e| e.borrow_mut().push(format!("attach {label}{carried}")));
            Ok(())
        }

        fn detach(&self, cx: &mut Cx<'_>, prompt: PromptId) {
            let label = label_of(cx, prompt);
            EVENTS.with(|e| e.borrow_mut().push(format!("detach {label}")));
        }

        fn suspend(&self, cx: &mut Cx<'_>, prompt: PromptId) {
            let label = label_of(cx, prompt);
            EVENTS.with(|e| e.borrow_mut().push(format!("suspend {label}")));
        }

        fn resume(&self, cx: &mut Cx<'_>, prompt: PromptId) {
            let label = label_of(cx, prompt);
            EVENTS.with(|e| e.borrow_mut().push(format!("resume {label}")));
        }
    }

    struct Observer;

    impl InvocationObserver for Observer {
        fn begin(&self, _cx: &mut Cx<'_>, inv: &Invocation, _def: &CommandDef, depth: usize) {
            SEEN.with(|s| s.borrow_mut().push((true, inv.id, depth, true)));
        }

        fn end(
            &self,
            _cx: &mut Cx<'_>,
            inv: &Invocation,
            _def: &CommandDef,
            depth: usize,
            result: &CmdResult,
        ) {
            SEEN.with(|s| s.borrow_mut().push((false, inv.id, depth, result.is_ok())));
        }
    }

    fn choose(label: &str, items: &[&str]) -> ArgSpec {
        ArgSpec::Choose {
            prompt: Arc::from(label),
            source: SourceSpec::Static(items.iter().map(|i| Arc::from(*i)).collect()),
        }
    }

    fn nested_prompts() -> TestCore {
        ANSWERS.with(|a| a.borrow_mut().clear());
        EVENTS.with(|e| e.borrow_mut().clear());
        SEEN.with(|s| s.borrow_mut().clear());
        let t = TestCore::new();
        update(&t, |cx| {
            let ed = cx.editor();
            let unit = ed.units.open("test");
            let mut reg = Registrar::new(ed, unit, OwnerClass::User);
            reg.prompt_completer(Rc::new(Recorder));
            reg.invocation_observer(Rc::new(Observer));
            let outer = CommandDef::anywhere("test.outer", "Ask and record.", Handler::Async(record))
                .with_args([choose("Outer: ", &["one", "two"])]);
            reg.command(outer).expect("a command");
            let inner = CommandDef::anywhere("test.inner", "Ask and record.", Handler::Async(record))
                .with_args([choose("Inner: ", &["x", "y"])]);
            reg.command(inner).expect("a command");
            reg.bind("global", "<f5>", Binding::command("test.outer"))
                .expect("bound");
            reg.bind("global", "<f6>", Binding::command("test.inner"))
                .expect("bound");
        });
        t
    }

    async fn run_ready() {
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
    }

    fn events() -> Vec<String> {
        EVENTS.with(|e| e.borrow().clone())
    }

    fn answers() -> Vec<ArgValue> {
        ANSWERS.with(|a| a.borrow().clone())
    }

    fn open_prompts(t: &TestCore) -> usize {
        t.core.read(|r| r.editor().prompts.len()).expect("free")
    }

    fn echo(t: &TestCore) -> Option<String> {
        t.core
            .read(|r| {
                let ed = r.editor();
                let frame = ed.focused_frame()?;
                ed.frames.get(frame)?.echo.message.as_deref().map(str::to_owned)
            })
            .expect("free")
    }

    async fn open_chain(t: &TestCore, keys: &mut Dispatcher, typed: &str) -> (PromptId, PromptId) {
        keys.input(&t.core, key("<f5>"));
        run_ready().await;
        let outer = update(t, |cx| {
            let id = innermost(cx.editor()).expect("the outer prompt");
            set_input(cx, id, typed).expect("typed");
            id
        });
        keys.input(&t.core, key("<f6>"));
        run_ready().await;
        let inner = update(t, |cx| innermost(cx.editor()).expect("the inner prompt"));
        (outer, inner)
    }

    #[test]
    fn a_launchers_prompt_opens_as_the_child_and_its_answer_resolves_the_chain() {
        let t = nested_prompts();
        LocalSet::new().block_on(&t.rt, async {
            let mut keys = Dispatcher::new();
            let (outer, inner) = open_chain(&t, &mut keys, "on").await;
            let (parent, launched, depth) = t
                .core
                .read(|r| {
                    let p = r.editor().prompts.get(inner).expect("the child");
                    (p.parent, p.launched, p.depth)
                })
                .expect("free");
            assert_eq!(
                parent,
                Some(outer),
                "the child's parent is the prompt it was started from"
            );
            assert!(launched && depth == 2);
            assert_eq!(
                events(),
                [
                    "attach Outer: ",
                    "suspend Outer: ",
                    "attach Inner:  carrying the input"
                ],
                "the parent's session hides, the child's takes its input"
            );
            update(&t, |cx| accept(cx, inner, ArgValue::Text(Arc::from("y"))));
            run_ready().await;
            assert_eq!(
                answers(),
                [ArgValue::Text(Arc::from("y"))],
                "only the launcher got an answer"
            );
            assert_eq!(open_prompts(&t), 0, "the chain resolved");
            assert_eq!(echo(&t), None, "the waiting command ended quietly");
            assert!(
                !events().iter().any(|e| e == "resume Outer: "),
                "the parent never showed again: {:?}",
                events()
            );
            let seen = SEEN.with(|s| s.borrow().clone());
            let root = seen.first().map(|s| s.1).expect("the outer began");
            assert!(
                seen.iter().all(|(_, id, _, _)| *id == root),
                "the launcher is seen inside its chain's root: {seen:?}"
            );
            assert_eq!(seen[1], (true, root, 2, true), "one level deeper");
            assert_eq!(
                seen.last(),
                Some(&(false, root, 1, true)),
                "the root ended Ok: {seen:?}"
            );
        });
    }

    #[test]
    fn a_secret_joins_no_history() {
        ANSWERS.with(|a| a.borrow_mut().clear());
        let t = TestCore::new();
        update(&t, |cx| {
            let ed = cx.editor();
            let unit = ed.units.open("test");
            let mut reg = Registrar::new(ed, unit, OwnerClass::User);
            let spec = ArgSpec::Text {
                prompt: Arc::from("Password: "),
                history: Some(Arc::from("secrets")),
                initial: Initial::Masked,
            };
            let def = CommandDef::anywhere("test.secret", "Ask and record.", Handler::Async(record))
                .with_args([spec]);
            reg.command(def).expect("a command");
            reg.bind("global", "<f5>", Binding::command("test.secret"))
                .expect("bound");
        });
        LocalSet::new().block_on(&t.rt, async {
            let mut keys = Dispatcher::new();
            keys.input(&t.core, key("<f5>"));
            run_ready().await;
            let masked = update(&t, |cx| {
                let ed = cx.editor();
                let id = innermost(ed).expect("the prompt");
                let view = ed.prompts.get(id).expect("open").view;
                buffer::is_masked(ed, view)
            });
            assert!(masked, "the prompt reads a secret");
            update(&t, |cx| {
                let id = innermost(cx.editor()).expect("the prompt");
                set_input(cx, id, "hunter2").expect("typed");
            });
            keys.input(&t.core, key("RET"));
            run_ready().await;
            assert_eq!(answers(), [ArgValue::Text(Arc::from("hunter2"))]);
            assert!(
                t.core.services().store.history("secrets").is_empty(),
                "no history keeps it"
            );
        });
    }

    fn type_secret(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
        let id = buffer::of_view(cx.editor(), inv.view).ok_or_else(|| CmdError::user("no prompt"))?;
        set_input(cx, id, "hunter2").map_err(|err| CmdError::user(err.to_string()))
    }

    fn core_with_secret() -> TestCore {
        let t = nested_prompts();
        update(&t, |cx| {
            let ed = cx.editor();
            let unit = ed.units.open("secret");
            let mut reg = Registrar::new(ed, unit, OwnerClass::User);
            let spec = ArgSpec::Text {
                prompt: Arc::from("Password: "),
                history: None,
                initial: Initial::Masked,
            };
            let def = CommandDef::anywhere("test.secret", "Ask and record.", Handler::Async(record))
                .with_args([spec]);
            reg.command(def).expect("a command");
            reg.command(CommandDef::anywhere(
                "test.type",
                "Type a secret.",
                Handler::Sync(type_secret),
            ))
            .expect("a command");
            reg.bind("global", "<f7>", Binding::command("test.secret"))
                .expect("bound");
            reg.bind("prompt", "<f8>", Binding::command("test.type"))
                .expect("bound");
        });
        t
    }

    fn prompt_text(t: &TestCore, id: PromptId) -> String {
        t.core
            .read(|r| {
                let ed = r.editor();
                let buffer = ed.prompts.get(id).expect("open").buffer;
                {
                    let text = ed.buffers.get(buffer).expect("its buffer").text();
                    text.slice(0..text.len()).to_string()
                }
            })
            .expect("free")
    }

    #[test]
    fn a_secret_stays_out_of_its_buffer_and_out_of_its_childrens_input() {
        let t = core_with_secret();
        LocalSet::new().block_on(&t.rt, async {
            let mut keys = Dispatcher::new();
            keys.input(&t.core, key("<f7>"));
            run_ready().await;
            let secret = update(&t, |cx| innermost(cx.editor()).expect("the secret prompt"));
            keys.input(&t.core, key("<f8>"));
            run_ready().await;
            assert_eq!(
                prompt_text(&t, secret),
                "Password: *******",
                "what a buffer index or an agent reads"
            );
            assert_eq!(
                update(&t, |cx| buffer::input(cx.editor(), secret)).as_deref(),
                Some("*******")
            );
            keys.input(&t.core, key("<f6>"));
            run_ready().await;
            let child = update(&t, |cx| innermost(cx.editor()).expect("the child"));
            assert_ne!(child, secret);
            assert_eq!(
                events().last().map(String::as_str),
                Some("attach Inner: "),
                "a secret carries nothing: {:?}",
                events()
            );
            keys.input(&t.core, key("C-g"));
            run_ready().await;
            keys.input(&t.core, key("RET"));
            run_ready().await;
            assert_eq!(
                answers(),
                [ArgValue::Text(Arc::from("hunter2"))],
                "the prompt answers with the text it hid"
            );
        });
    }
}
