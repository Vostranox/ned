// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use common::{TestCore, mode_def, with_loop};
use ned_base::{BufferId, CancelToken, KeymapId, ModeId, StateId, SubId, UnitId};
use ned_core::AsyncCx;
use ned_core::buffer::BufferSpec;
use ned_core::buffer::lifecycle::PLAIN;
use ned_core::cx::Cx;
use ned_core::event::{EventKind, HookErrors, Scope, Subscription, Veto};
use ned_core::modal::initial;
use ned_core::modal::normal_toggle::{self, Toggled};
use ned_core::modal::state::{self, INSERT, NORMAL, SPECIAL, StateDef, StateKind};
use ned_core::mode::activate;
use ned_core::mode::detect::{self, FileRule, Matcher};
use ned_core::mode::{self as modes, Detect, ModeKind, ModePredicate};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::{Callback, Handle, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use ned_display::CursorShape;
use ned_text::{Selection, Text};
use smallvec::SmallVec;

type Log = Rc<RefCell<Vec<String>>>;

struct Script {
    name: String,
    log: Log,
    answer: Result<Value, ScriptError>,
}

impl ScriptFn for Script {
    fn call(&self, core: &AsyncCx, _args: Vec<Value>) -> Result<Value, ScriptError> {
        assert!(!core.in_update(), "{} ran under the editor's borrow", self.name);
        self.log.borrow_mut().push(self.name.clone());
        self.answer.clone()
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, _cancel: CancelToken) -> ScriptTask {
        let result = self.call(core, args);
        Box::pin(std::future::ready(result))
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc {
            file: Arc::from("test.lua"),
            line: 1,
        }
    }
}

fn answering(log: &Log, name: &str, answer: Result<Value, ScriptError>) -> Callback {
    Callback::Script(Rc::new(Script {
        name: name.to_owned(),
        log: Rc::clone(log),
        answer,
    }))
}

fn rust(log: &Log, name: &str) -> Callback {
    let (log, name) = (Rc::clone(log), name.to_owned());
    Callback::Rust(Rc::new(move |_: &mut Cx<'_>, _: &[Value]| {
        log.borrow_mut().push(name.clone());
        Ok(Value::Nil)
    }))
}

fn taken(log: &Log) -> Vec<String> {
    log.borrow_mut().drain(..).collect()
}

fn sub(kind: EventKind, priority: i16, callback: Callback) -> Subscription {
    Subscription {
        id: SubId::default(),
        kind,
        priority,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback,
        owner: UnitId::default(),
    }
}

fn register(t: &TestCore, name: &str, f: impl FnOnce(&mut Registrar<'_>)) -> UnitId {
    t.core
        .update(|cx| {
            let unit = cx.editor().units.open(name);
            f(&mut Registrar::new(cx.editor(), unit, OwnerClass::User));
            unit
        })
        .expect("free")
}

/// Rolls `unit` back, newest registration first, as a failing load unit does.
fn roll_back(t: &TestCore, unit: UnitId) {
    t.core
        .update(|cx| {
            for inverse in cx.editor().units.take_inverses(unit) {
                inverse(cx);
            }
        })
        .expect("free");
}

fn id_of(t: &TestCore, name: &str) -> ModeId {
    t.core
        .read(|r| modes::named(r.editor(), name))
        .expect("free")
        .unwrap_or_else(|| panic!("no mode {name}"))
}

fn id_of_in(cx: &mut Cx<'_>, name: &str) -> ModeId {
    modes::named(cx.editor(), name).expect("defined")
}

fn state_id(t: &TestCore, name: &str) -> StateId {
    t.core
        .read(|r| state::named(r.editor(), name))
        .expect("free")
        .unwrap_or_else(|| panic!("no state {name}"))
}

fn state_in(core: &AsyncCx, b: BufferId) -> String {
    core.read(|r| {
        let ed = r.editor();
        let s = ed.buffers.get(b).expect("a buffer").modal.state;
        ed.reg.states.get(s).expect("a state").name.to_string()
    })
    .expect("free")
}

fn state_name(t: &TestCore, b: BufferId) -> String {
    state_in(&t.core, b)
}

fn major(t: &TestCore, b: BufferId) -> String {
    t.core
        .read(|r| {
            let ed = r.editor();
            let m = ed.buffers.get(b).expect("a buffer").major;
            ed.reg.modes.get(m).expect("a mode").name.to_string()
        })
        .expect("free")
}

fn minors(t: &TestCore, b: BufferId) -> SmallVec<[ModeId; 8]> {
    t.core
        .read(|r| activate::active_minors(r.editor(), b))
        .expect("free")
}

fn messages(core: &AsyncCx) -> Vec<String> {
    core.read(|r| r.editor().messages.lines().map(|l| l.to_string()).collect())
        .expect("free")
}

fn buffer_in(t: &TestCore, name: &str) -> BufferId {
    let m = id_of(t, name);
    t.core
        .update(|cx| {
            let b = cx.editor().create_buffer(BufferSpec::scratch(name));
            activate::set_major(cx, b, m).expect("a major mode");
            b
        })
        .expect("free")
}

fn modal_table(t: &TestCore) -> UnitId {
    register(t, "scheme", |reg| {
        for mode in ["plain", "help-page", "code", "text"] {
            initial::set(reg, mode, NORMAL).expect("a state");
        }
    })
}

async fn run_ready() {
    for _ in 0..1_000 {
        tokio::task::yield_now().await;
    }
}

mod modal {
    use super::*;

    fn state_def(name: &str, kind: StateKind, cursor: CursorShape) -> StateDef {
        StateDef {
            id: StateId(0),
            name: Arc::from(name),
            place: Arc::from(name),
            keymap: KeymapId(0),
            kind,
            cursor: Some(cursor),
            indicator: None,
            ime: kind == StateKind::Insert,
            on_enter: None,
            on_exit: None,
        }
    }

    /// Meow's `amalgamated-deletions` in `tests/data/oracles/undo/replays.txt` keeps the
    /// session start as a fixed character index.
    #[test]
    fn deleting_before_the_session_start_leaves_the_mark_where_it_started() {
        let t = TestCore::new();
        let b = t.scratch();
        let view = t.window();
        let (normal, insert) = (state_id(&t, NORMAL), state_id(&t, INSERT));
        let select = |cx: &mut Cx<'_>, head, mark| {
            let ed = cx.editor();
            ed.flush(b);
            let sels = &mut ed.views[view].sels;
            sels.set(
                0,
                Selection {
                    head,
                    mark,
                    ..*sels.primary()
                },
            );
        };
        t.core
            .update(|cx| {
                cx.edit(b)
                    .expect("writable")
                    .insert(0, "alpha beta gamma\n")
                    .expect("inserted");
                ned_core::modal::enter(cx, b, normal).expect("normal");
                select(cx, 10, Some(17));
                ned_core::modal::enter(cx, b, insert).expect("insert");
            })
            .expect("free");
        for at in [10, 9, 8] {
            t.core
                .update(|cx| {
                    cx.edit(b).expect("writable").delete(at - 1..at).expect("deleted");
                    select(cx, at - 1, Some(at + 6));
                })
                .expect("free");
        }
        t.core
            .update(|cx| ned_core::modal::enter(cx, b, normal).expect("normal"))
            .expect("free");
        assert_eq!(t.text(b), "alpha b gamma\n");
        t.core
            .update(|cx| {
                let ed = cx.editor();
                ed.flush(b);
                let primary = *ed.views[view].sels.primary();
                assert_eq!(
                    (primary.head, primary.mark),
                    (7, Some(10)),
                    "the oracle's point and mark"
                );
                let buffer = ed.buffers.get_mut(b).expect("scratch");
                let ring: Vec<_> = buffer.marks.iter().collect();
                let old = ring.first().and_then(|a| buffer.derived().anchors.pos(*a));
                assert_eq!(old, Some(14), "the previous mark went onto the mark ring");
            })
            .expect("free");
    }

    fn toggle(t: &TestCore, b: BufferId) -> Toggled {
        t.core
            .update(|cx| normal_toggle::toggle(cx, b))
            .expect("free")
            .expect("the buffer and its states")
    }

    fn enter_named(t: &TestCore, b: BufferId, name: &str) {
        let s = state_id(t, name);
        t.core
            .update(|cx| ned_core::modal::enter(cx, b, s))
            .expect("free")
            .expect("the buffer and the state");
    }

    fn remembered(t: &TestCore, b: BufferId) -> Option<String> {
        t.core
            .read(|r| {
                let ed = r.editor();
                let s = ed.buffers.get(b).expect("a buffer").modal.remembered?;
                Some(ed.reg.states.get(s).expect("a state").name.to_string())
            })
            .expect("free")
    }

    fn feature_state(t: &TestCore, name: &str, kind: StateKind) -> UnitId {
        let name = name.to_string();
        register(t, "feature", move |reg| {
            state::register(reg, state_def(&name, kind, CursorShape::Box)).expect("a state");
        })
    }

    #[test]
    fn a_removed_state_gives_way_to_the_buffers_own_state() {
        let t = TestCore::new();
        modal_table(&t);
        let feature = feature_state(&t, "browse", StateKind::Command);
        let old = state_id(&t, "browse");
        let page = buffer_in(&t, "page");
        let text = buffer_in(&t, "text");
        let again = buffer_in(&t, "page");
        for b in [page, text, again] {
            enter_named(&t, b, "browse");
            toggle(&t, b);
        }
        roll_back(&t, feature);
        let why: Arc<str> = Arc::from("No browse state any more");
        assert_eq!(
            toggle(&t, page),
            Toggled::Instead {
                state: state_id(&t, SPECIAL),
                why: Arc::clone(&why),
            }
        );
        assert_eq!(state_name(&t, page), SPECIAL);
        assert_eq!(toggle(&t, text), Toggled::Stayed(why), "its own state is normal");
        assert_eq!(
            (state_name(&t, text), remembered(&t, text)),
            (NORMAL.to_string(), None)
        );
        // After a reload the toggle must find the new state by name.
        feature_state(&t, "browse", StateKind::Command);
        let browse = state_id(&t, "browse");
        assert_ne!(browse, old);
        assert_eq!(toggle(&t, again), Toggled::Off(browse));
        assert_eq!(state_name(&t, again), "browse");
    }
}

mod mode {
    use super::*;

    fn detector(t: &TestCore) -> impl Fn(&str, &str) -> Option<String> {
        move |path: &str, text: &str| {
            t.core
                .update(|cx| {
                    let ed = cx.editor();
                    let m = detect::detect(ed, Some(Path::new(path)), &Text::from(text))?;
                    Some(ed.reg.modes.get(m)?.name.to_string())
                })
                .expect("free")
        }
    }

    #[test]
    fn detection_follows_emacs_order_and_rules_win_over_modes() {
        let t = TestCore::new();
        let rules = register(&t, "detection", |reg| {
            let text = reg.editor().reg.modes.id("text").expect("text");
            let code = reg.editor().reg.modes.id("code").expect("code");
            let mut python = mode_def("test-python", ModeKind::Major, Some(code));
            python.detect = Detect {
                files: vec![Arc::from("*.py")],
                interpreters: vec![Arc::from("python[0-9.]*")],
                ..Detect::default()
            };
            reg.mode(python).expect("test-python");
            let mut xml = mode_def("xml", ModeKind::Major, Some(text));
            xml.detect.first_line = Some(Arc::from(r"^<\?xml"));
            reg.mode(xml).expect("xml");
            let mut commit = mode_def("test-commit", ModeKind::Major, Some(text));
            commit.detect.files = vec![Arc::from(".git/COMMIT_EDITMSG")];
            reg.mode(commit).expect("test-commit");
            detect::add_rule(
                reg,
                FileRule {
                    matcher: Matcher::Glob(Arc::from("*.txt")),
                    mode: Arc::from("test-markdown"),
                },
            )
            .expect("a rule naming a later mode");
        });
        let detected = detector(&t);
        assert_eq!(detected("/a/b.py", ""), Some("test-python".to_owned()));
        assert_eq!(
            detected("/a/script", "#!/usr/bin/env python3\n"),
            Some("test-python".to_owned())
        );
        assert_eq!(
            detected("/a/b.py", "# -*- mode: text -*-\n"),
            Some("text".to_owned()),
            "a cookie first"
        );
        assert_eq!(
            detected("/a/b.txt", "#!/usr/bin/python\n"),
            Some("test-python".to_owned()),
            "interpreter before name"
        );
        assert_eq!(
            detected("/a/b.conf", "<?xml version=\"1.0\"?>\n"),
            Some("xml".to_owned())
        );
        assert_eq!(
            detected("/r/.git/COMMIT_EDITMSG", "fix\n"),
            Some("test-commit".to_owned())
        );
        assert_eq!(
            detected("/a/b.txt", ""),
            Some("text".to_owned()),
            "a rule naming an undefined mode is skipped"
        );
        register(&t, "test-markdown", |reg| {
            let text = reg.editor().reg.modes.id("text").expect("text");
            reg.mode(mode_def("test-markdown", ModeKind::Major, Some(text)))
                .expect("test-markdown");
        });
        assert_eq!(
            detected("/a/b.txt", ""),
            Some("test-markdown".to_owned()),
            "the rule wins once it is defined"
        );
        roll_back(&t, rules);
        assert_eq!(
            detected("/a/b.txt", ""),
            Some("text".to_owned()),
            "rolled back with its unit"
        );
        assert_eq!(detected("/a/b.unknown", ""), None);
    }

    /// File names and mode cookies honor remaps. Setting a mode directly bypasses them.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reads the oracle from the tree, off any core"
    )]
    fn remaps_select_modes_as_the_users_emacs_does() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/keymap/remap.tsv");
        let oracle = std::fs::read_to_string(&path).expect("the O10 oracle");
        let ned_mode = |emacs: &str| match emacs {
            "glsl-mode" | "glsl-ts-mode" => "glsl",
            "adh-glsl-mode" => "adh-glsl",
            other => panic!("no ned mode stands for {other}"),
        };
        let t = TestCore::new();
        let languages = ned_lang::Languages::builtin().expect("the built-in manifests");
        register(&t, "languages", |reg| {
            let code = reg.editor().reg.modes.id("code").expect("code");
            for def in languages.iter() {
                if reg.editor().reg.modes.id(&def.name).is_none() {
                    let mut mode = mode_def(&def.name, ModeKind::Major, Some(code));
                    mode.detect = def.detect.clone();
                    reg.mode(mode).expect("a language's mode");
                }
            }
        });
        let detected = detector(&t);
        let mut rows = 0;
        for profile in ["default", "example"] {
            if profile == "example" {
                register(&t, "example profile", |reg| {
                    let glsl = reg.editor().reg.modes.id("glsl").expect("glsl");
                    reg.mode(mode_def("adh-glsl", ModeKind::Major, Some(glsl)))
                        .expect("adh-glsl");
                    detect::add_remap(reg, &[Arc::from("glsl")], Arc::from("adh-glsl")).expect("a remap");
                });
            }
            for line in oracle.lines().filter(|l| l.starts_with(&format!("{profile}\t"))) {
                let [_, how, what, want] = line.split('\t').collect::<Vec<_>>()[..] else {
                    panic!("an O10 row has four fields: {line:?}");
                };
                let got = match how {
                    "auto" => detected(&format!("/src/{what}"), ""),
                    "remap" => detected("/src/notes", &format!("// -*- mode: {} -*-\n", ned_mode(what))),
                    "command" => {
                        let b = buffer_in(&t, ned_mode(what));
                        t.core
                            .read(|r| {
                                let ed = r.editor();
                                let major = ed.buffers.get(b)?.major;
                                Some(ed.reg.modes.get(major)?.name.to_string())
                            })
                            .expect("free")
                    }
                    other => panic!("no O10 row kind {other}"),
                };
                let want = if want == "nil" { what } else { want };
                assert_eq!(got.as_deref(), Some(ned_mode(want)), "{line}");
                rows += 1;
            }
        }
        assert_eq!(rows, 36, "every row of the oracle");
    }

    /// A Lua setup can call `ned.mode.set` while the activation chain is still running.
    struct Switching {
        log: Log,
        to: &'static str,
    }

    impl ScriptFn for Switching {
        fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
            let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
                panic!("a setup gets its buffer");
            };
            self.log.borrow_mut().push(String::from("switching setup"));
            core.update(|cx| {
                assert!(activate::activating(cx.editor(), *b), "inside the chain");
                let m = id_of_in(cx, self.to);
                activate::set_major(cx, *b, m).expect("queued");
            })
            .expect("free");
            Ok(Value::Nil)
        }

        fn start(&self, core: &AsyncCx, args: Vec<Value>, _cancel: CancelToken) -> ScriptTask {
            let result = self.call(core, args);
            Box::pin(std::future::ready(result))
        }

        fn origin(&self) -> SourceLoc {
            SourceLoc {
                file: Arc::from("test.lua"),
                line: 2,
            }
        }
    }

    #[test]
    fn a_setup_that_keeps_switching_stops_at_the_depth_limit_and_the_buffer_stays_usable() {
        let t = TestCore::new();
        let log: Log = Log::default();
        register(&t, "modes", |reg| {
            let mut looping = mode_def("looping", ModeKind::Major, Some(PLAIN));
            looping.setup = Some(Callback::Script(Rc::new(Switching {
                log: Rc::clone(&log),
                to: "looping",
            })));
            reg.mode(looping).expect("looping");
        });
        let b = buffer_in(&t, "looping");
        let runs = taken(&log).len();
        assert!(
            runs > 1 && runs <= ned_core::runtime::MAX_DEPTH as usize,
            "{runs} runs: each queued request ran, until the depth limit"
        );
        let messages = messages(&t.core);
        assert!(
            messages.iter().any(|m| m.contains("hook depth exceeded")),
            "{messages:?}"
        );
        assert!(
            !t.core
                .read(|r| activate::activating(r.editor(), b))
                .expect("free"),
            "the dropped chain cleared the flag"
        );
        let text = id_of(&t, "text");
        t.core
            .update(|cx| activate::set_major(cx, b, text).expect("text"))
            .expect("free");
        assert_eq!(major(&t, b), "text", "the buffer takes a new mode again");
    }

    #[test]
    fn a_mode_defined_again_takes_over_what_was_in_the_old_one() {
        let t = TestCore::new();
        let log: Log = Log::default();
        let code = id_of(&t, "code");
        let init = register(&t, "init.lua", |reg| {
            reg.mode(mode_def("test-rust", ModeKind::Major, Some(code)))
                .expect("test-rust");
        });
        let old = id_of(&t, "test-rust");
        register(&t, "package", |reg| {
            reg.mode(mode_def("test-rust-ts", ModeKind::Major, Some(old)))
                .expect("a mode deriving from rust");
            reg.mode(mode_def("spell", ModeKind::Minor { global: false }, None))
                .expect("spell");
            reg.on(Subscription {
                scope: Scope::Mode(old),
                ..sub(EventKind::BufferSaved, 0, rust(&log, "saved in rust"))
            });
        });
        let (package, spell) = (register(&t, "globalize", |_| {}), id_of(&t, "spell"));
        t.core
            .update(|cx| {
                let predicate = ModePredicate::Derived(old);
                activate::globalize(
                    cx,
                    (package, OwnerClass::User),
                    spell,
                    predicate,
                    HookErrors::Report,
                )
                .expect("globalized");
            })
            .expect("free");
        let b = buffer_in(&t, "test-rust");
        roll_back(&t, init);
        register(&t, "reload init.lua", |reg| {
            reg.mode(mode_def("test-rust", ModeKind::Major, Some(code)))
                .expect("rust again");
        });
        let new = id_of(&t, "test-rust");
        assert_ne!(new, old, "a new definition");
        t.core
            .read(|r| {
                let ed = r.editor();
                assert_eq!(
                    ed.buffers.get(b).expect("b").major,
                    new,
                    "the buffer follows the name"
                );
                let ts = modes::named(ed, "test-rust-ts").expect("test-rust-ts");
                assert!(
                    modes::def::derived_p(&ed.reg.modes, ts, new),
                    "a derived mode follows its parent"
                );
            })
            .expect("free");
        t.core
            .update(|cx| activate::set_major(cx, b, new).expect("test-rust"))
            .expect("free");
        assert!(
            minors(&t, b).contains(&spell),
            "the globalization's predicate follows the mode"
        );
        with_loop(t, async |core| {
            core.update(|cx| cx.emit(EventKind::BufferSaved, Some(b), Vec::new()))
                .expect("free");
            run_ready().await;
            assert_eq!(taken(&log), ["saved in rust"], "so does a mode scope");
        });
    }
}

mod event {
    use super::*;

    #[test]
    fn a_killed_buffers_last_event_reaches_its_scopes_and_its_subscriptions_go() {
        let t = TestCore::new();
        let log: Log = Log::default();
        let text = id_of(&t, "text");
        let b = buffer_in(&t, "text");
        register(&t, "subs", |reg| {
            reg.on(sub(EventKind::BufferKilled, 0, rust(&log, "global")));
            reg.on(Subscription {
                scope: Scope::Mode(text),
                ..sub(EventKind::BufferKilled, 0, rust(&log, "text"))
            });
            reg.on(Subscription {
                scope: Scope::Buffer(b),
                ..sub(EventKind::BufferKilled, 0, rust(&log, "own"))
            });
            reg.on(Subscription {
                scope: Scope::Buffer(b),
                ..sub(EventKind::BufferSaved, 0, rust(&log, "own saved"))
            });
        });
        with_loop(t, async |core| {
            let count = || core.read(|r| r.editor().reg.subscriptions.len()).expect("free");
            let before = count();
            // `Editor::kill_buffer` queues `buffer.killed` before removing the buffer.
            core.update(|cx| cx.editor().kill_buffer(b)).expect("free");
            run_ready().await;
            assert_eq!(
                taken(&log),
                ["global", "text", "own"],
                "the kill reaches the scopes of the modes it was in"
            );
            assert_eq!(count(), before - 2, "its own subscriptions went with it");
        });
    }

    #[test]
    fn a_panicking_rust_subscriber_is_contained_and_the_others_still_run() {
        let t = TestCore::new();
        let log: Log = Log::default();
        register(&t, "subs", |reg| {
            let bomb = Callback::Rust(Rc::new(|_: &mut Cx<'_>, _: &[Value]| {
                panic!("a subscriber with a bug")
            }));
            reg.on(sub(EventKind::Idle, 1, bomb));
            reg.on(sub(EventKind::Idle, 0, rust(&log, "after")));
        });
        with_loop(t, async |core| {
            core.update(|cx| cx.emit(EventKind::Idle, None, Vec::new()))
                .expect("free");
            run_ready().await;
            assert_eq!(taken(&log), ["after"]);
            assert!(core.read(|r| r.editor().is_tainted()).expect("free"), "S21");
        });
    }

    struct Prompting {
        asked: Rc<Cell<u32>>,
        quits: u32,
    }

    impl ScriptFn for Prompting {
        fn call(&self, _core: &AsyncCx, _args: Vec<Value>) -> Result<Value, ScriptError> {
            unreachable!("a query starts its subscribers")
        }

        fn start(&self, _core: &AsyncCx, _args: Vec<Value>, _cancel: CancelToken) -> ScriptTask {
            let n = self.asked.get() + 1;
            self.asked.set(n);
            // What a Lua coroutine ends with when the user quits its prompt.
            let answer = if n <= self.quits {
                Err(ScriptError::Interrupted("C-g".into()))
            } else {
                Ok(Value::Bool(false))
            };
            Box::pin(std::future::ready(answer))
        }

        fn origin(&self) -> SourceLoc {
            SourceLoc {
                file: Arc::from("guard.lua"),
                line: 1,
            }
        }
    }

    #[test]
    fn c_g_at_a_guards_prompt_neither_disables_nor_skips_it() {
        let t = TestCore::new();
        let asked = Rc::new(Cell::new(0));
        let guard = Callback::Script(Rc::new(Prompting {
            asked: Rc::clone(&asked),
            quits: 3,
        }));
        let mut id = None;
        register(&t, "guard", |reg| {
            id = Some(reg.on(sub(EventKind::ExitQuery, 0, guard)));
        });
        let id = id.expect("subscribed");
        with_loop(t, async |core| {
            let query = || ned_core::event::query(core, EventKind::ExitQuery, None, Vec::new());
            for i in 0..3 {
                assert_eq!(query().await, Err(Veto::Quit), "C-g #{i} stops the exit");
            }
            let stats = core
                .read(|r| r.editor().reg.subscriptions.stats(id))
                .expect("free")
                .expect("listed");
            assert_eq!(
                (stats.failures, stats.disabled),
                (0, false),
                "a C-g is the user's, not the guard's failure"
            );
            assert!(
                matches!(query().await, Err(Veto::By(_))),
                "the guard is still asked, and refuses"
            );
            assert_eq!(asked.get(), 4);
            assert!(!messages(core).iter().any(|m| m.contains("disabled after")));
        });
    }

    #[test]
    fn a_once_guard_goes_only_once_it_answered() {
        let t = TestCore::new();
        let log: Log = Log::default();
        let base = t.core.read(|r| r.editor().reg.subscriptions.len()).expect("free");
        register(&t, "guards", |reg| {
            reg.on(sub(
                EventKind::ExitQuery,
                10,
                answering(&log, "refuses", Ok(Value::Bool(false))),
            ));
            reg.on(Subscription {
                once: true,
                ..sub(
                    EventKind::ExitQuery,
                    0,
                    answering(&log, "once", Ok(Value::Bool(true))),
                )
            });
        });
        with_loop(t, async |core| {
            let query = || ned_core::event::query(core, EventKind::ExitQuery, None, Vec::new());
            let count = || core.read(|r| r.editor().reg.subscriptions.len()).expect("free");
            assert!(matches!(query().await, Err(Veto::By(_))));
            assert_eq!(taken(&log), ["refuses"]);
            assert_eq!(count(), base + 2, "the once guard was not asked, so it stays");
            core.update(|cx| {
                let subs = &mut cx.editor().reg.subscriptions;
                let refuser = subs.iter().find(|s| s.priority == 10).map(|s| s.id);
                subs.remove(refuser.expect("the refuser"));
            })
            .expect("free");
            assert_eq!(query().await, Ok(()));
            assert_eq!(taken(&log), ["once"]);
            assert_eq!(count(), base, "asked once, gone");
        });
    }
}
