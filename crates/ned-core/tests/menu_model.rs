// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

mod menu {
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::Arc;

    use futures_util::future::LocalBoxFuture;
    use ned_core::command::args::{ArgResolver, ArgSpec, ArgValue};
    use ned_core::command::dispatch::{ResolvedCall, dispatch};
    use ned_core::command::invocation::Invocation;
    use ned_core::command::{CmdError, InvokeOrigin};
    use ned_core::cx::{AsyncCx, Cx};
    use ned_display::{InputOrigin, parse_keys};
    use tokio::task::LocalSet;

    use ned_core::menu::engine;
    use ned_core::menu::history;
    use ned_core::menu::{
        DEFAULT_DETAIL, MenuOption, MenuSpec, OptionKind, Switch, args, close, define, press, start,
    };
    use ned_core::registry::{OwnerClass, Registrar};

    use crate::common::TestCore;

    fn s(text: &str) -> Arc<str> {
        Arc::from(text)
    }

    fn commit() -> MenuSpec {
        let mut spec = MenuSpec::new("git.commit", "Commit");
        spec.value = vec![s("--verbose")];
        spec.switches = vec![
            Switch {
                id: s("--all"),
                key: s("-a"),
                arg: s("--all"),
                stored_as: None,
                exclusive: None,
                desc: s("Stage all modified and deleted files"),
                detail: DEFAULT_DETAIL,
            },
            Switch {
                id: s("--verbose"),
                key: s("-v"),
                arg: s("--verbose"),
                stored_as: None,
                exclusive: None,
                desc: s("Show diff of changes to be committed"),
                detail: DEFAULT_DETAIL,
            },
        ];
        spec.options = vec![MenuOption {
            id: s("--author="),
            key: s("-A"),
            arg: s("--author="),
            desc: s("Override the author"),
            choices: Vec::new(),
            source: None,
            multi: false,
            exclusive: None,
            kind: OptionKind::Equals,
            detail: DEFAULT_DETAIL,
        }];
        spec
    }

    fn editor() -> TestCore {
        let t = TestCore::new();
        crate::common::update(&t, |cx| {
            let unit = cx.editor().units.open("menus");
            let mut reg = Registrar::new(cx.editor(), unit, OwnerClass::User);
            define(&mut reg, commit()).expect("the commit menu");
            define(&mut reg, MenuSpec::new("git.more", "More")).expect("the second menu");
        });
        t
    }

    fn open(t: &TestCore, name: &str) {
        t.core
            .update(|cx| start(cx, name))
            .expect("free")
            .expect("the menu opens");
    }

    fn current(t: &TestCore) -> Vec<String> {
        t.core
            .read(|r| args(r.editor()).iter().map(|a| a.to_string()).collect())
            .expect("free")
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test owns the two sessions' state directory"
    )]
    fn resetting_a_saved_menu_survives_another_editors_history_change() {
        use ned_base::ManualClock;
        use ned_store::{DocSchema, schema::menus::Menus};

        for reset_first in [false, true] {
            let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("menu-reset-{reset_first}-{}", std::process::id()));
            let session = || {
                let clock = Arc::new(ManualClock::new());
                let t = TestCore::with_state_clock(&dir, clock.clone());
                t.core
                    .update(|cx| {
                        let unit = cx.editor().units.open("menus");
                        define(&mut Registrar::new(cx.editor(), unit, OwnerClass::User), commit())
                            .expect("menu");
                    })
                    .expect("free");
                let store = &t.core.services().store;
                history::preload(store);
                t.rt.block_on(store.load_all());
                open(&t, "git.commit");
                (t, clock)
            };
            let save = |t: &TestCore, clock: &ManualClock| {
                // A delayed document counts as idle until it is due. Run this editor's
                // writer to completion before the next editor reads or updates the file.
                clock.advance(Menus::SAVE_DELAY);
                t.rt.block_on(t.core.services().store.until_idle());
            };
            let (a, clock_a) = session();
            a.core
                .update(|cx| press(cx, "-a"))
                .expect("free")
                .expect("switch");
            a.core.update(engine::save_value).expect("free");
            save(&a, &clock_a);
            let (b, clock_b) = session();
            assert_eq!(current(&b), ["--all", "--verbose"]);
            a.core.update(engine::reset_value).expect("free");
            history::remember(&b.core.services().store, "git.more", &[s("--other")]);
            if reset_first {
                save(&a, &clock_a);
                save(&b, &clock_b);
            } else {
                save(&b, &clock_b);
                save(&a, &clock_a);
            }
            let (again, _) = session();
            assert_eq!(current(&again), ["--verbose"]);
            assert_eq!(
                history::history(&again.core.services().store, "git.more"),
                [vec![s("--other")]]
            );
            std::fs::remove_dir_all(dir).expect("clean up");
        }
    }

    fn user_edit(
        cx: &mut Cx<'_>,
        menu: &str,
        entries: Vec<(&str, Option<ned_core::menu::edit::Change>)>,
    ) -> ned_core::menu::edit::Registration {
        use ned_core::menu::edit::{self, Edit};
        let edit = Edit {
            source: s("init.lua"),
            entries: entries.into_iter().map(|(id, change)| (s(id), change)).collect(),
            ..Edit::default()
        };
        let unit = cx.editor().units.open("init.lua edit");
        edit::install_edits(
            cx,
            unit,
            OwnerClass::User,
            &std::collections::BTreeMap::new(),
            [(s(menu), edit)].into(),
        )
        .expect("a valid edit")
    }

    #[test]
    fn a_saved_menu_distinguishes_an_omitted_switch_from_an_explicit_off_choice() {
        let t = editor();
        let store = t.core.services().store.clone();
        let mut spec = commit();
        spec.inherited_switches = &[("--verbose", "--no-verbose")];
        let read = || {
            t.core
                .update(|cx| engine::command_value_of(cx, &spec))
                .expect("free")
        };

        history::save(&store, &spec.name, Some(&[s("--all"), s("--obsolete")]));
        assert_eq!(read(), [s("--verbose"), s("--all")]);
        assert_eq!(history::saved(&store, &spec.name), Some(vec![s("--all")]));

        history::save(
            &store,
            &spec.name,
            Some(&[s("--no-verbose"), s("--all"), s("--obsolete")]),
        );
        assert_eq!(read(), [s("--all")]);
        assert_eq!(
            history::saved(&store, &spec.name),
            Some(vec![s("--no-verbose"), s("--all")])
        );
        assert_eq!(read(), [s("--all")]);
    }

    #[test]
    fn a_switch_an_edit_hides_or_removes_gives_nothing_and_its_saved_value_stays() {
        use ned_core::menu::edit::Change;
        let hide = || {
            Some(Change {
                detail: Some(0),
                ..Change::default()
            })
        };
        for change in [hide(), None] {
            let t = editor();
            let store = t.core.services().store.clone();
            history::save(&store, "git.commit", Some(&[s("--all"), s("--verbose")]));
            let edit = t
                .core
                .update(|cx| user_edit(cx, "git.commit", vec![("--all", change.clone())]))
                .expect("free");
            let value = t
                .core
                .update(|cx| engine::command_value(cx, "git.commit"))
                .expect("free");
            assert_eq!(
                value,
                Some(vec![s("--verbose")]),
                "a commit run outside the menu stages nothing more"
            );
            open(&t, "git.commit");
            assert_eq!(current(&t), ["--verbose"], "nor one run from it");
            assert_eq!(
                history::saved(&store, "git.commit"),
                Some(vec![s("--all"), s("--verbose")]),
                "the store keeps it"
            );
            t.core.update(engine::close_all).expect("free");
            t.core.update(|cx| edit.remove(cx)).expect("free");
            open(&t, "git.commit");
            assert_eq!(current(&t), ["--all", "--verbose"], "without the edit it is back");
        }
    }

    #[test]
    fn a_value_read_while_an_edit_removes_an_earlier_option_goes_to_its_own_option() {
        let t = TestCore::new();
        t.core
            .update(|cx| {
                let unit = cx.editor().units.open("menus");
                let mut reg = Registrar::new(cx.editor(), unit, OwnerClass::User);
                let mut spec = MenuSpec::new("test.messages", "Messages");
                let option = |key: &str, arg: &str| MenuOption {
                    id: s(arg),
                    key: s(key),
                    arg: s(arg),
                    desc: s(arg),
                    choices: Vec::new(),
                    source: None,
                    multi: false,
                    exclusive: None,
                    kind: OptionKind::Equals,
                    detail: DEFAULT_DETAIL,
                };
                spec.options = vec![
                    option("-A", "--author="),
                    option("-C", "--reuse-message="),
                    option("-c", "--reedit-message="),
                ];
                define(&mut reg, spec).expect("the menu");
            })
            .expect("free");
        open(&t, "test.messages");
        let prompt = Prompt {
            answer: "HEAD",
            meanwhile: |cx| drop(user_edit(cx, "test.messages", vec![("--author=", None)])),
        };
        dispatch_keys(&t, "-C", prompt);
        assert_eq!(current(&t), ["--reuse-message=HEAD"]);
    }

    struct Prompt {
        answer: &'static str,
        meanwhile: fn(&mut Cx<'_>),
    }

    impl ArgResolver for Prompt {
        fn resolve(
            &self,
            core: AsyncCx,
            _: Invocation,
            _: ArgSpec,
        ) -> LocalBoxFuture<'static, Result<ArgValue, CmdError>> {
            core.update(self.meanwhile).expect("free");
            let answer = ArgValue::Text(Arc::from(self.answer));
            Box::pin(async move { Ok(answer) })
        }
    }

    fn dispatch_keys(t: &TestCore, keys: &str, prompt: impl ArgResolver + 'static) {
        let (id, frame, view) = t
            .core
            .update(|cx| {
                let unit = cx.editor().units.open("prompt");
                Registrar::new(cx.editor(), unit, OwnerClass::User).arg_resolver(Rc::new(prompt));
                let ed = cx.editor();
                let frame = ed.focused_frame().expect("a frame");
                let view = ed.focused_view(frame).expect("a window");
                (
                    ed.reg.commands.id("menu.dispatch").expect("the command"),
                    frame,
                    view,
                )
            })
            .expect("free");
        let call = ResolvedCall {
            command: id,
            keys: parse_keys(keys).expect("keys"),
            origin: InvokeOrigin::Key,
            input: InputOrigin::Interactive,
            args: None,
            prefix: None,
            shift_translated: false,
            frame,
            view,
            press: None,
        };
        LocalSet::new().block_on(&t.rt, async {
            dispatch(&t.core, call);
            for _ in 0..200 {
                tokio::task::yield_now().await;
            }
        });
    }

    #[test]
    fn a_value_read_while_its_menu_closed_is_dropped() {
        let t = editor();
        open(&t, "git.commit");
        let prompt = Prompt {
            answer: "Jane",
            meanwhile: |cx| {
                start(cx, "git.more").expect("another menu on top");
            },
        };
        dispatch_keys(&t, "-A", prompt);
        t.core.update(close).expect("free");
        assert_eq!(
            current(&t),
            ["--verbose"],
            "the commit menu's arguments are unchanged"
        );
    }
}
