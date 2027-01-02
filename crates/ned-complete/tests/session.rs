// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

#[path = "support/option.rs"]
mod option;
#[path = "support/prompt.rs"]
mod prompt;

mod session {
    use super::option::set_option;
    use super::prompt::prompt_input;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use ned_app::headless::{Harness, HarnessOpts};
    use ned_base::CancelToken;
    use ned_complete::input::joined;
    use ned_complete::presenter::Layout;
    use ned_complete::session::{
        Choice, PickerDef, SessionSpec, TRIM_DELAY, define_picker, pick, pick_named,
    };
    use ned_complete::source::fixed::StaticSource;
    use ned_complete::source::inproc::{InProcSource, ProduceFn};
    use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};
    use ned_core::Cx;
    use ned_core::command::{CmdError, Initial};
    use ned_core::list::index::{FileRef, LocPos, Target};
    use ned_core::prompt::Asker;
    use ned_core::registry::{OwnerClass, Registrar};
    use ned_core::runtime::TaskScope;
    use ned_core::value::Value;
    use ned_core::view::float::Z_PICKER;
    use ned_lua::Vm;

    fn inline_text(h: &Harness) -> String {
        h.core()
            .read(|r| ned_complete::presenter::inline::shown(r.editor()))
            .expect("free")
            .map(|text| text.to_string())
            .unwrap_or_default()
    }

    fn harness() -> Harness {
        Harness::new(HarnessOpts::default()).expect("the harness starts")
    }

    fn eval(h: &mut Harness, code: &str) -> Value {
        let source = code.to_owned();
        h.run("test.lua", move |core| async move {
            let vm = Vm::of(&core).expect("the editor has a VM");
            vm.eval(&core, "test.lua", &source)
        })
        .expect("the evaluation ran")
        .unwrap_or_else(|err| panic!("{code}: {err}"))
    }

    fn check_command_pickers(h: &mut Harness, layout: &str) {
        let shown = |h: &mut Harness| eval(h, "return ned.picker.session().layout");
        h.keys("M-x").settle();
        assert_eq!(shown(h), Value::from(layout), "command.execute");
        h.type_text("help.describe_command").keys("RET").settle();
        assert!(prompt_input(h).is_empty(), "the command name was submitted");
        assert_eq!(shown(h), Value::from(layout), "help.describe_command");
        h.keys("C-g");
    }

    #[test]
    fn command_pickers_float_by_default() {
        check_command_pickers(&mut harness(), "float");
    }

    #[test]
    fn submitting_a_command_after_its_split_lost_its_last_row_leaves_the_text_alone() {
        use ned_app::headless::ext::pointer;
        use ned_core::view::{Axis, ops};

        let mut h = harness();
        let lower = h.update(|cx| {
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("frame");
            let upper = ops::selected(ed, frame).expect("window");
            let lower = ops::split(cx, upper, Axis::Vertical, true, Some(2)).expect("split");
            ops::select(cx.editor(), lower).expect("lower window");
            lower
        });
        h.type_text("keep")
            .keys("C-a M-x")
            .type_text("edit.kill_line")
            .settle();
        assert_eq!(prompt_input(&h), "edit.kill_line");
        pointer::call(&mut h, "resize", vec![Value::Int(80), Value::Int(3)]).expect("resize");
        assert!(!h.update(|cx| ops::is_shown(cx.editor(), lower)));
        h.keys("RET").settle();
        assert_eq!(scratch(&h), "keep");
        assert!(
            h.buffer("Messages").contains("window is not shown"),
            "{}",
            h.screen()
        );
    }

    #[test]
    fn an_explicit_inline_layout_keeps_command_pickers_in_the_echo_area() {
        let mut h = harness();
        set_option(&mut h, "prompt.layout", Value::from("inline"));
        check_command_pickers(&mut h, "inline");
    }

    fn asking(h: &mut Harness, ask: &str) {
        asking_on(h, "test.ask", "<f5>", ask);
    }

    fn asking_on(h: &mut Harness, name: &str, key: &str, ask: &str) {
        eval(
            h,
            &format!(
                r#"ned.command.define("{name}", {{
                     doc = "Ask and insert the answer.",
                     run = function(cx) cx.buffer:insert("<" .. tostring({ask}) .. ">") end,
                   }})
                   ned.keymap.set("global", "{key}", "{name}")"#
            ),
        );
    }

    fn scratch(h: &Harness) -> String {
        h.buffer("scratch")
    }

    type Picked = Rc<RefCell<Option<Result<Choice, CmdError>>>>;

    fn start_named(h: &mut Harness, name: &'static str) -> Picked {
        let slot: Picked = Rc::new(RefCell::new(None));
        let out = Rc::clone(&slot);
        let finished = h.run("test.pick", move |core| async move {
            let asker = core
                .read(|r| Asker::focused(r.editor(), CancelToken::detached()))
                .expect("free")
                .expect("a frame");
            *out.borrow_mut() = Some(pick_named(&core, asker, name).await);
        });
        assert!(finished.is_none(), "the picker waits for keys");
        slot
    }

    fn chosen(slot: &Picked) -> String {
        match slot.borrow().as_ref().expect("the pick ended") {
            Ok(Choice::Candidate(c)) => format!("candidate {}", c.text),
            Ok(Choice::Input(text)) => format!("input {text}"),
            Err(err) => format!("error {err}"),
        }
    }

    #[test]
    fn a_prompt_of_many_rows_hands_their_memory_back_once_it_closes() {
        let mut h = harness();
        set_option(&mut h, "prompt.layout", Value::from("inline"));
        let trims = ned_platform::mem::trims;
        asking(&mut h, r#"ned.prompt.choose{prompt = "Pick: ", items = ITEMS}"#);
        let pick_and_quit = |h: &mut Harness, items: &str| {
            eval(h, &format!("ITEMS = {{{items}}}"));
            h.keys("<f5>");
            assert!(!inline_text(h).is_empty(), "the rows came before the close");
            h.keys("C-g");
            h.advance(TRIM_DELAY);
            ned_base::reaper::barrier();
        };
        eval(&mut h, "ned.opt.prompt.trim_min_rows = 3");
        let before = trims();
        pick_and_quit(&mut h, r#""alpha", "beta""#);
        assert_eq!(trims(), before, "fewer rows than prompt.trim_min_rows");
        pick_and_quit(&mut h, r#""alpha", "beta", "gamma""#);
        let trimmed = before + u64::from(ned_platform::mem::SUPPORTED);
        assert_eq!(trims(), trimmed, "one trim, where the allocator has one");
        eval(&mut h, "ned.opt.prompt.trim_memory = false");
        pick_and_quit(&mut h, r#""alpha", "beta", "gamma""#);
        assert_eq!(trims(), trimmed, "turned off");

        eval(&mut h, "ned.opt.prompt.trim_memory = true");
        start(&mut h, || {
            let produce: ProduceFn = Arc::new(|req: &SourceRequest, sink: &CandidateSink| {
                let rows = if req.input.starts_with("many") { 3 } else { 1 };
                let batch = (1..=rows)
                    .map(|i| Candidate::new(format!("{}-{i}", req.input)))
                    .collect();
                let _ = sink.push_blocking(CandidateBatch(batch));
            });
            let source = InProcSource::new("narrowing", Category::Text, produce, true);
            SessionSpec::new("Rows: ", Rc::new(source))
        });
        h.keys("m a n y");
        h.advance(ned_complete::session::ASYNC_DEBOUNCE);
        h.keys("<backspace> <backspace> <backspace> <backspace> f e w");
        h.advance(ned_complete::session::ASYNC_DEBOUNCE);
        assert_eq!(inline_text(&h), "few-1");
        h.keys("C-g");
        h.advance(TRIM_DELAY);
        ned_base::reaper::barrier();
        assert_eq!(
            trims(),
            trimmed + u64::from(ned_platform::mem::SUPPORTED),
            "the most rows it held count"
        );
    }

    fn current(h: &mut Harness) -> Value {
        eval(h, "return ned.picker.session().current")
    }

    fn start(h: &mut Harness, spec: impl FnOnce() -> SessionSpec + 'static) -> Picked {
        let slot: Picked = Rc::new(RefCell::new(None));
        let out = Rc::clone(&slot);
        h.run("test.pick", move |core| async move {
            let asker = core
                .read(|r| Asker::focused(r.editor(), CancelToken::detached()))
                .expect("free")
                .expect("a frame");
            *out.borrow_mut() = Some(pick(&core, asker, spec()).await);
        });
        slot
    }

    fn live_listing() -> (Harness, Picked) {
        let mut h = harness();
        set_option(&mut h, "prompt.layout", Value::from("list"));
        eval(&mut h, r#"ned.keymap.set("prompt", "M-a", "prompt.export")"#);
        let slot = start(&mut h, || SessionSpec {
            initial: Initial::Text(Arc::from("rows3")),
            ..SessionSpec::new(
                "Find: ",
                Rc::new(Trickling(Category::Location, Duration::from_secs(1))),
            )
        });
        assert!(h.screen().contains("rows3-2"));
        (h, slot)
    }

    #[test]
    fn exporting_a_live_listing_waits_for_the_last_batch() {
        let (mut h, slot) = live_listing();
        eval(&mut h, "assert(not pcall(ned.picker.export))");
        assert!(slot.borrow().is_none(), "the prompt stays open for export");
        h.keys("M-a");
        assert!(
            slot.borrow().is_none(),
            "partial results must not finish the prompt"
        );
        h.advance(Duration::from_millis(300));
        assert!(
            slot.borrow().is_none(),
            "an expired input gate must not finish the export"
        );
        h.advance(Duration::from_millis(700));
        h.settle();
        let result = h.buffer("results: rows3");
        assert!(
            result.contains("rows3-1") && result.contains("rows3-3"),
            "{result}"
        );
    }

    #[test]
    fn cancelling_an_export_during_the_wait_keeps_late_rows_out_of_results() {
        let (mut h, _slot) = live_listing();
        h.keys("M-a");
        h.advance(Duration::from_millis(300));
        h.keys("C-g");
        h.advance(Duration::from_secs(1));
        h.settle();
        assert!(h.update(|cx| cx.editor().buffers.by_name("results: rows3").is_none()));
    }

    fn click(h: &Harness, name: &str) -> ned_display::UiMsg {
        use ned_display::{InputEvent, Mods, MouseButton, PointerKind, UiMsg, hit_test};

        let frame = &h.snapshot().frames[0];
        let list = frame.floats.iter().find(|f| f.z == Z_PICKER).expect("list");
        let rect = list.content_box();
        let mut y = rect.y;
        for row in &list.rows {
            if row.text.contains(name) {
                let pos = ((rect.x + 12) as f32, (y + 1) as f32);
                let hit = hit_test(frame, pos.0, pos.1).expect("row");
                assert_eq!(hit.area, ned_display::HitArea::Float);
                assert!(hit.buffer.is_some());
                return UiMsg::Input(InputEvent::Pointer {
                    seq: ned_base::InputSeq::default(),
                    frame: frame.id,
                    kind: PointerKind::Press {
                        button: MouseButton::Left,
                        clicks: 1,
                    },
                    hit: Some(hit),
                    pos,
                    mods: Mods::empty(),
                });
            }
            y += i32::from(row.height);
        }
        panic!("no {name} row");
    }

    #[test]
    fn a_click_cannot_accept_the_row_that_replaced_the_one_shown() {
        let mut h = harness();
        let slot = start(&mut h, || SessionSpec {
            layout: Some(Layout::Picker),
            ..SessionSpec::new(
                "Pick: ",
                Rc::new(StaticSource::new(
                    "names",
                    Category::Text,
                    vec![Candidate::new("alpha"), Candidate::new("bravo")],
                )),
            )
        });
        h.settle();
        let stale = click(&h, "alpha");
        h.type_text("brav").settle();
        h.send(stale).settle();
        assert!(slot.borrow().is_none());
        let fresh = click(&h, "bravo");
        h.send(fresh).settle();
        assert_eq!(chosen(&slot), "candidate bravo");
    }

    #[test]
    fn help_search_clicks_follow_the_page_that_was_displayed() {
        let mut h = Harness::new(HarnessOpts {
            cols: 180,
            rows: 55,
            files: vec![("dir/a.txt".into(), "a".into())],
            ..HarnessOpts::default()
        })
        .expect("the harness starts");
        let dir = h.path("dir");
        eval(&mut h, &format!("ned.dir.open({:?})", dir.to_string_lossy()));
        h.settle().keys("M-x help.search RET").settle();
        let collapsed = h.buffer("picker");
        assert!(
            collapsed.contains("… ") && collapsed.contains(" more"),
            "{collapsed}"
        );
        let more = click(&h, " more");
        h.send(more).settle();
        let expanded = h.buffer("picker");
        assert!(!expanded.is_empty() && !expanded.contains(" more"), "{expanded}");

        h.keys("M-1").settle();
        let narrow = |h: &mut Harness| eval(h, "return ned.picker.session().narrow");
        assert_eq!(narrow(&mut h), Value::from("c"));
        let stale = click(&h, "All ");
        h.type_text("file.find").settle();
        h.send(stale).settle();
        assert_eq!(narrow(&mut h), Value::from("c"));
        let fresh = click(&h, "All ");
        h.send(fresh).settle();
        assert_eq!(narrow(&mut h), Value::from("*"));
        h.keys("C-g");
    }

    #[test]
    fn matcher_can_submit_a_choice_after_a_long_paste_of_predicates() {
        let mut h = harness();
        let slot = start(&mut h, || {
            let rows = vec![Candidate::new("café"), Candidate::new("tea")];
            SessionSpec::new(
                "Pick: ",
                Rc::new(StaticSource::new("names", Category::Text, rows)),
            )
        });
        set_input(&mut h, &format!("{}tea", "!".repeat(50_000)));
        assert_eq!(current(&mut h), Value::Str(Arc::from("tea")));
        h.keys("RET");
        assert_eq!(chosen(&slot), "candidate tea");
    }

    /// Undo can look like typing at the end because the restored path may start with
    /// the same `/` or `~/` that remains after tidying.
    #[test]
    fn an_undone_tidy_is_not_tidied_again() {
        let mut h = file_prompt(&[("src/main.rs", "\n")]);
        for restart in ["/", "~/"] {
            h.keys("<f5>");
            let seed = prompt_input(&h);
            h.type_text(restart);
            assert_eq!(prompt_input(&h), restart, "the path restarts");
            h.keys("C-_");
            assert_eq!(
                prompt_input(&h),
                format!("{seed}{restart}"),
                "the undo's text stays"
            );
            h.keys("C-g");
        }
    }

    #[derive(Default)]
    struct Live(RefCell<Option<(SourceRequest, CandidateSink)>>);

    impl Source for Live {
        fn name(&self) -> &str {
            "live"
        }

        fn category(&self) -> Category {
            Category::Text
        }

        fn literal_query(&self) -> bool {
            true
        }

        fn start(&self, _: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
            // A partial result leaves the request running while the next key is typed.
            let partial = Candidate::new(format!("{}-row", req.input));
            assert!(sink.try_push(CandidateBatch(vec![partial])).is_ok());
            self.0.replace(Some((req, sink)));
            Ok(())
        }
    }

    #[test]
    fn covering_a_file_picker_cancels_its_pending_lua_export() {
        struct Walk(Rc<Live>);

        impl Source for Walk {
            fn name(&self) -> &str {
                "find"
            }

            fn category(&self) -> Category {
                Category::File
            }

            fn is_async(&self) -> bool {
                true
            }

            fn start(
                &self,
                cx: &mut Cx<'_>,
                req: SourceRequest,
                sink: CandidateSink,
            ) -> Result<(), CmdError> {
                self.0.start(cx, req, sink)
            }
        }

        let mut h = harness();
        let live = Rc::new(Live::default());
        let source = Rc::clone(&live);
        let parent = start(&mut h, move || SessionSpec {
            initial: Initial::Text(Arc::from("deep")),
            ..SessionSpec::new("Find: ", Rc::new(Walk(source)))
        });
        let (first, first_sink) = live.0.take().expect("initial page");
        eval(&mut h, "ned.picker.export()");
        let (expanded, sink) = live.0.take().expect("uncapped walk");
        assert!(first.cancel.is_cancelled());
        first_sink.close();
        let child = start(&mut h, grouped_echo);
        assert!(expanded.cancel.is_cancelled());
        sink.close();
        h.settle();
        assert!(parent.borrow().is_none() && child.borrow().is_none());
        assert!(h.update(|cx| cx.editor().buffers.by_name("dir: deep").is_none()));
        h.keys("C-g");
        assert_eq!(prompt_input(&h), "deep");
        h.keys("C-g");
    }

    #[test]
    fn editing_a_live_query_cancels_its_request_before_the_next_debounce() {
        let mut h = harness();
        let live = Rc::new(Live::default());
        let source = Rc::clone(&live);
        let _slot = start(&mut h, move || SessionSpec::new("Live: ", source));
        set_input(&mut h, "x");
        h.advance(ned_complete::session::ASYNC_DEBOUNCE);
        let request = || live.0.borrow().as_ref().expect("a running request").0.clone();
        let first = request();
        assert_eq!(&*first.input, "x");
        set_input(&mut h, "x  -");
        assert!(first.cancel.is_cancelled());
        assert!(
            request().cancel.same(&first.cancel),
            "the next request is still debouncing"
        );
        h.advance(ned_complete::session::ASYNC_DEBOUNCE);
        let second = request();
        assert_eq!(&*second.input, "x  -", "the server gets the literal query");
        assert!(second.options.is_empty());
        h.keys("C-g");
        assert!(
            second.cancel.is_cancelled(),
            "closing the picker cancels its request"
        );
    }

    #[test]
    fn a_file_action_waits_for_an_exact_match_after_the_streamed_default() {
        #[derive(Default)]
        struct Tracked(RefCell<Option<CandidateSink>>);

        impl Source for Tracked {
            fn name(&self) -> &str {
                "tracked"
            }

            fn category(&self) -> Category {
                Category::File
            }

            fn streams_rows(&self) -> bool {
                true
            }

            fn start(&self, _: &mut Cx<'_>, _: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
                assert!(
                    sink.try_push(CandidateBatch(vec![Candidate::new("README.md")]))
                        .is_ok()
                );
                self.0.replace(Some(sink));
                Ok(())
            }
        }

        let mut h = harness();
        eval(&mut h, r#"ned.keymap.set("prompt", "<f6>", "act.copy")"#);
        let source = Rc::new(Tracked::default());
        let held = Rc::clone(&source);
        let _slot = start(&mut h, move || SessionSpec {
            default: Some(Arc::from("README.md")),
            ..SessionSpec::new("Tracked files: ", source)
        });
        h.type_text("README");
        assert_eq!(current(&mut h), Value::from("README.md"));
        h.keys("<f6>");
        assert!(h.update(|cx| cx.editor().kill.is_empty()));
        let sink = held.0.take().expect("pending listing");
        assert!(
            sink.try_push(CandidateBatch(vec![Candidate::new("README")]))
                .is_ok()
        );
        sink.close();
        h.settle();
        let copied = h.update(|cx| cx.editor().kill.current().expect("copied file").joined());
        assert!(copied.ends_with("README"), "{copied}");
        h.keys("C-g");
    }

    #[derive(Default)]
    struct Slow(RefCell<Option<CandidateSink>>, Option<Duration>);

    impl Source for Slow {
        fn name(&self) -> &str {
            "slow"
        }

        fn debounce(&self) -> Duration {
            self.1.unwrap_or(ned_complete::session::ASYNC_DEBOUNCE)
        }

        fn category(&self) -> Category {
            Category::Text
        }

        fn is_async(&self) -> bool {
            true
        }

        fn start(&self, _: &mut Cx<'_>, _: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
            // The harness waits for the first batch. Leave the search open without a hit.
            assert!(
                sink.try_push(CandidateBatch(vec![Candidate::new("unrelated")]))
                    .is_ok()
            );
            self.0.replace(Some(sink));
            Ok(())
        }
    }

    fn recipients(h: &mut Harness) -> (Picked, Rc<Slow>, Candidate, Candidate) {
        use ned_core::buffer::BufferSpec;

        set_option(h, "prompt.layout", Value::from("list"));
        let held = Rc::new(Slow::default());
        let source = held.clone();
        let [a, b] = h.update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("recipients");
            let def = PickerDef {
                name: Arc::from("recipients"),
                build: Rc::new(move |_, _| {
                    Ok(SessionSpec {
                        layout: Some(Layout::Picker),
                        initial: Initial::Text(joined("send", "term").into()),
                        require_match: true,
                        sort: ned_complete::session::SortOrder::Store,
                        ..SessionSpec::new("Send to: ", source.clone())
                    })
                }),
            };
            define_picker(&mut Registrar::new(ed, unit, OwnerClass::User), def).expect("picker");
            ["term-a", "term-b"].map(|name| {
                let buffer = ed
                    .buffers
                    .by_name(name)
                    .unwrap_or_else(|| ed.create_buffer(BufferSpec::scratch(name)));
                let mut row = Candidate::new(name)
                    .with_key(name)
                    .with_target(Target::Buffer(buffer));
                row.menu = Some("live.actions");
                row
            })
        });
        let slot = start_named(h, "recipients");
        let sink = held.0.take().expect("first run");
        assert!(sink.try_push(CandidateBatch(vec![a.clone(), b.clone()])).is_ok());
        sink.close();
        h.settle();
        assert_eq!(current(h), Value::from("term-a"));
        (slot, held, a, b)
    }

    #[test]
    fn a_click_during_refresh_belongs_to_the_displayed_terminal_job() {
        use ned_app::headless::ext;

        for replacement in [None, Some("restarted"), Some("term-b")] {
            let mut h = Harness::new(HarnessOpts {
                services: ext::services("term"),
                ..Default::default()
            })
            .expect("editor");
            // Also exercise a real exit when a PTY backend is available.
            let exit = replacement.is_none()
                && ext::term::call(&mut h, "engine", vec![]).expect("engine") == Value::from("ghostty");
            if exit {
                eval(
                    &mut h,
                    r#"
                    local cmd = ned.os == "windows"
                        and {"powershell.exe", "-NoProfile", "-Command", "echo ready; [Console]::ReadLine()"}
                        or {"/bin/sh", "-c", "echo ready; read answer"}
                    a = ned.terminal.open {name="term-a", cmd=cmd, placement="hidden"}
                    b = ned.terminal.open {name="term-b", cmd=cmd, placement="hidden"}
                "#,
                );
                let ready = vec![Value::from("term-b"), Value::from("ready"), Value::Int(10000)];
                assert_eq!(
                    ext::term::call(&mut h, "wait_screen", ready).expect("ready"),
                    Value::Bool(true)
                );
            }
            let (slot, held, a, b) = recipients(&mut h);
            if exit {
                eval(&mut h, r#"b:send_keys("RET")"#);
                let exited = vec![Value::from("term-b"), Value::Int(10000)];
                assert_eq!(
                    ext::term::call(&mut h, "wait_exit", exited).expect("exit"),
                    Value::Bool(true)
                );
            }
            h.update(|cx| ned_complete::session::rebuild(cx, "recipients"));
            let sink = held.0.take().expect("refresh");
            let line = h
                .buffer("picker")
                .lines()
                .position(|line| line.contains("term-b"))
                .expect("row");
            let spec = Value::Map(Rc::new(
                [
                    (Arc::from("buffer"), Value::from("picker")),
                    (
                        Arc::from("row"),
                        Value::Int(i64::try_from(line).expect("row number")),
                    ),
                    (Arc::from("col"), Value::Int(1)),
                ]
                .into(),
            ));
            ext::pointer::call(&mut h, "click", vec![spec]).expect("click");
            assert_eq!(current(&mut h), Value::from("term-b"));
            assert!(slot.borrow().is_none(), "the click waits for the refreshed rows");
            let mut rows = vec![a];
            if let Some(key) = replacement {
                rows.push(b.with_key(key));
            }
            assert!(sink.try_push(CandidateBatch(rows)).is_ok());
            sink.close();
            h.settle();
            if replacement == Some("term-b") {
                assert_eq!(chosen(&slot), "candidate term-b");
            } else {
                assert!(slot.borrow().is_none(), "an exit or restart needs another choice");
                h.keys("C-g");
            }
            if exit {
                eval(&mut h, "a:kill()");
            }
        }
    }

    #[test]
    fn a_slow_refresh_keeps_the_settled_count_and_row_styles() {
        let mut h = harness();
        let (_slot, held, a, b) = recipients(&mut h);
        let picker = |snap: &ned_display::Snapshot| {
            snap.frames[0]
                .floats
                .iter()
                .find(|f| f.z == Z_PICKER)
                .expect("picker")
                .clone()
        };
        let before = picker(h.snapshot());
        assert!(before.rows[0].text.contains("1/2"));
        h.record_snapshots();
        h.update(|cx| ned_complete::session::rebuild(cx, "recipients"));
        h.advance(ned_complete::session::SLOW_SEARCH);
        let sink = held.0.take().expect("refresh");
        assert!(sink.try_push(CandidateBatch(vec![a, b])).is_ok());
        sink.close();
        h.settle();
        for snap in h.snapshots() {
            assert_eq!(picker(&snap), before, "including the count face");
        }
        set_input(&mut h, &joined("edited", "term"));
        h.advance(ned_complete::session::ASYNC_DEBOUNCE + ned_complete::session::SLOW_SEARCH);
        let pending = picker(h.snapshot());
        assert!(!pending.rows[0].text.contains("1/2"));
        assert!(pending.rows.iter().all(|row| !row.text.contains("term-a")));
        held.0.take().expect("edited query").close();
        h.keys("C-g");
    }

    #[test]
    fn copy_uses_the_input_when_the_new_search_has_no_visible_answer() {
        let mut h = harness();
        eval(&mut h, r#"ned.keymap.set("prompt", "<f6>", "completion.copy")"#);
        let (_slot, held, ..) = recipients(&mut h);
        set_input(&mut h, &joined("edited", "term"));
        h.keys("<f6>").advance(Duration::from_secs(1));
        let copied = h.update(|cx| cx.editor().kill.current().expect("copied input").joined());
        assert_eq!(&*copied, "term");
        held.0.take().expect("edited query").close();
        h.keys("C-g");
    }

    #[test]
    fn tab_rotates_the_visible_groups_while_the_next_search_is_pending() {
        let mut h = harness();
        let held = Rc::new(Slow::default());
        let source = Rc::clone(&held);
        let _slot = start(&mut h, move || SessionSpec {
            layout: Some(Layout::List),
            require_match: true,
            sort: ned_complete::session::SortOrder::Store,
            ..SessionSpec::new("Search: ", source)
        });
        set_input(&mut h, &joined("abc", "hit"));
        let sink = held.0.take().expect("first search");
        let rows = vec![
            Candidate::new("hit one").with_group("A"),
            Candidate::new("hit two").with_group("B"),
        ];
        assert!(sink.try_push(CandidateBatch(rows)).is_ok());
        sink.close();
        h.settle();
        assert_eq!(current(&mut h), Value::from("hit one"));
        set_input(&mut h, &joined("abcd", "hit"));
        h.keys("TAB");
        let pending = held.0.take().expect("second search");
        h.advance(ned_complete::session::SLOW_SEARCH);
        assert_eq!(current(&mut h), Value::from("hit two"));
        pending.close();
        h.keys("C-g");
    }

    #[test]
    fn an_action_waits_for_the_first_matching_batch_of_a_slow_search() {
        let mut h = harness();
        eval(&mut h, r#"ned.keymap.set("prompt", "<f6>", "act.copy")"#);
        let held = Rc::new(Slow::default());
        let source = Rc::clone(&held);
        let _slot = start(&mut h, move || SessionSpec {
            layout: Some(Layout::List),
            require_match: true,
            ..SessionSpec::new("Search: ", source)
        });
        set_input(&mut h, &joined("abc", "hit"));
        h.keys("<f6>");
        h.advance(Duration::from_secs(1));
        let sink = held.0.take().expect("pending search");
        assert!(h.update(|cx| cx.editor().kill.is_empty()));
        assert!(
            sink.try_push(CandidateBatch(vec![Candidate::new("abc-miss")]))
                .is_ok()
        );
        h.settle();
        assert!(h.update(|cx| cx.editor().kill.is_empty()));
        assert!(
            sink.try_push(CandidateBatch(vec![Candidate::new("abc-hit")]))
                .is_ok()
        );
        h.settle();
        let copied = h.update(|cx| cx.editor().kill.current().expect("copied row").joined());
        assert_eq!(&*copied, "abc-hit");
        sink.close();
        h.keys("C-g");
    }

    #[test]
    fn return_during_the_debounce_chooses_from_the_new_query() {
        /// Keep the streams open to simulate partial server responses.
        #[derive(Default)]
        struct Answer(RefCell<Vec<CandidateSink>>);

        impl Source for Answer {
            fn name(&self) -> &str {
                "answer"
            }

            fn category(&self) -> Category {
                Category::Text
            }

            fn is_async(&self) -> bool {
                true
            }

            fn start(&self, _: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
                // The first batch lets the matcher settle. Only the initial search matches the local filter.
                let row = if req.input.as_ref() == "abc" {
                    "abc-hit"
                } else {
                    "unrelated"
                };
                assert!(sink.try_push(CandidateBatch(vec![Candidate::new(row)])).is_ok());
                self.0.borrow_mut().push(sink);
                Ok(())
            }
        }

        for retyped in [false, true] {
            let mut h = harness();
            let source = Rc::new(Answer::default());
            let held = Rc::clone(&source);
            let slot = start(&mut h, move || SessionSpec::new("Answer: ", source));
            set_input(&mut h, &joined("abc", "hit"));
            h.advance(ned_complete::session::ASYNC_DEBOUNCE);
            set_input(&mut h, &joined("abcd", "hit"));
            h.keys("RET");
            assert!(slot.borrow().is_none(), "Enter waits for the debounced run");
            h.advance(ned_complete::session::ASYNC_DEBOUNCE);
            h.advance(Duration::from_secs(2));
            assert!(
                slot.borrow().is_none(),
                "the old row cannot answer when the input gate expires"
            );
            if retyped {
                set_input(&mut h, &joined("abcde", "hit"));
                h.advance(ned_complete::session::ASYNC_DEBOUNCE);
            }
            let answer = if retyped { "abcde-hit" } else { "abcd-hit" };
            {
                let sinks = held.0.borrow();
                let current = sinks.last().expect("current search");
                assert!(
                    current
                        .try_push(CandidateBatch(vec![Candidate::new(answer)]))
                        .is_ok()
                );
                current.close();
            }
            h.settle();
            if retyped {
                assert!(slot.borrow().is_none(), "typing cancels the earlier Enter");
                h.keys("RET");
            }
            assert_eq!(chosen(&slot), format!("candidate {answer}"));
        }
    }

    #[test]
    fn return_accepts_a_matching_literal_batch_while_the_stream_remains_open() {
        let mut h = harness();
        let slot = start(&mut h, || SessionSpec::new("Answer: ", Rc::new(Live::default())));
        set_input(&mut h, "x");
        h.advance(ned_complete::session::ASYNC_DEBOUNCE);
        h.keys("y RET");
        assert!(slot.borrow().is_none(), "RET waits for the debounced run");
        h.advance(ned_complete::session::ASYNC_DEBOUNCE);
        assert_eq!(chosen(&slot), "candidate xy-row");
    }

    #[test]
    fn a_cut_report_after_freezing_expands_the_same_search() {
        use ned_complete::session::{SearchReport, report};

        let mut h = harness();
        let first = Arc::new(std::sync::OnceLock::new());
        let token = Arc::clone(&first);
        let produce: ProduceFn = Arc::new(move |req, sink| {
            let row = if token.set(req.cancel.clone()).is_ok() {
                "first-row"
            } else {
                "expanded-row"
            };
            let _ = sink.push_blocking(CandidateBatch(vec![Candidate::new(row)]));
        });
        let source = InProcSource::new("find", Category::File, produce, true).with_debounce(Duration::ZERO);
        let _slot = start(&mut h, move || SessionSpec::new("Find: ", Rc::new(source)));
        set_input(&mut h, "deep");
        h.settle();
        set_input(&mut h, &joined("deep", "row"));
        h.settle();
        assert_eq!(current(&mut h), Value::from("first-row"));
        report(
            &h.core().services().core,
            first.get().expect("first run"),
            SearchReport::Cut,
        );
        h.settle();
        assert_eq!(current(&mut h), Value::from("expanded-row"));
        h.keys("C-g");
    }

    fn grouped_echo() -> SessionSpec {
        let produce: ProduceFn = Arc::new(|req: &SourceRequest, sink: &CandidateSink| {
            let batch = ["a.rs", "a.rs", "b.rs"]
                .iter()
                .enumerate()
                .map(|(i, file)| Candidate::new(format!("{}-{i}", req.input)).with_group(*file))
                .collect();
            let _ = sink.push_blocking(CandidateBatch(batch));
        });
        let source = InProcSource::new("grep", Category::Text, produce, true).with_debounce(Duration::ZERO);
        SessionSpec {
            sort: ned_complete::session::SortOrder::Store,
            ..SessionSpec::new("Grep: ", Rc::new(source))
        }
    }

    fn set_input(h: &mut Harness, text: &str) {
        let text = text.to_owned();
        h.update(move |cx| {
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("a frame");
            let prompt = ned_core::prompt::buffer::innermost(ed, frame).expect("a prompt");
            ned_core::prompt::buffer::set_input(cx, prompt, &text).expect("set");
        });
    }

    fn previewed(h: &Harness) -> String {
        h.core()
            .read(|r| {
                let ed = r.editor();
                let frame = ed.focused_frame()?;
                let float = ed
                    .frames
                    .get(frame)?
                    .floats
                    .iter()
                    .find(|f| f.z == Z_PICKER + 1)?;
                let buffer = ed.views.get(float.view)?.buffer;
                Some(ed.buffers.get(buffer)?.name().to_string())
            })
            .expect("free")
            .unwrap_or_default()
    }

    #[test]
    fn a_location_preview_stays_until_the_next_search_can_resolve_its_own_rows() {
        use ned_core::buffer::BufferSpec;

        let mut h = harness();
        let [first, second] = h.update(|cx| {
            ["first", "second"].map(|name| {
                let b = cx.editor().create_buffer(BufferSpec::scratch(name));
                Candidate::new(format!("{name} hit")).with_target(Target::Location {
                    file: FileRef::Buffer(b),
                    at: LocPos::Byte(0),
                    end: None,
                })
            })
        });
        let held = Rc::new(Slow(RefCell::default(), Some(Duration::ZERO)));
        let source = Rc::clone(&held);
        let _slot = start(&mut h, move || SessionSpec {
            layout: Some(Layout::Picker),
            initial: Initial::Text(joined("a", "hit").into()),
            position: Some(Rc::new(|_, at| Some(at))),
            ..SessionSpec::new("Go to: ", source)
        });
        for (candidate, name, next) in [(first, "first", "b"), (second, "second", "c")] {
            let sink = held.0.take().expect("running search");
            assert!(sink.try_push(CandidateBatch(vec![candidate])).is_ok());
            sink.close();
            h.settle();
            assert_eq!(previewed(&h), name);
            set_input(&mut h, &joined(next, "hit"));
            assert_eq!(previewed(&h), name, "waiting for a matching batch");
        }
        held.0.take().expect("final search").close();
        h.settle();
        assert_eq!(previewed(&h), "picker-preview");
        h.keys("C-g");
    }

    #[test]
    fn pickers_go_with_the_unit_that_defined_them() {
        let mut h = harness();
        let register = |h: &mut Harness, name: &str, item: &'static str| {
            h.update(|cx| {
                let unit = cx.editor().units.open(name);
                let def = PickerDef {
                    name: Arc::from("letters"),
                    build: Rc::new(move |_, _| {
                        let source = StaticSource::new("x", Category::Text, vec![Candidate::new(item)]);
                        Ok(SessionSpec::new("Letter: ", Rc::new(source)))
                    }),
                };
                define_picker(&mut Registrar::new(cx.editor(), unit, OwnerClass::User), def)
                    .expect("defined");
                unit
            })
        };
        register(&mut h, "test", "alpha");
        let unit = register(&mut h, "later", "omega");
        let slot = start_named(&mut h, "letters");
        h.keys("RET");
        assert_eq!(chosen(&slot), "candidate omega", "the newest definition wins");
        h.update(|cx| ned_core::unit::rollback(cx, unit));
        let slot = start_named(&mut h, "letters");
        h.keys("RET");
        assert_eq!(chosen(&slot), "candidate alpha", "the earlier one is back");
    }

    const TRICKLE: Duration = Duration::from_millis(50);

    struct Trickling(Category, Duration);

    impl Source for Trickling {
        fn name(&self) -> &str {
            "trickling"
        }

        fn category(&self) -> Category {
            self.0.clone()
        }

        fn is_async(&self) -> bool {
            true
        }

        fn debounce(&self) -> Duration {
            Duration::ZERO
        }

        fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
            let input = req.input.to_string();
            let extension = if self.0 == Category::File { ".rs" } else { "" };
            let mut rows: Vec<Candidate> = (1..=3)
                .map(|k| Candidate::new(format!("{input}-{k}{extension}")))
                .collect();
            let rest = rows.split_off(2);
            let at = cx.services().clock.now() + self.1;
            cx.spawn(TaskScope::Detached, "test.trickling", move |core| {
                Box::pin(async move {
                    // A run the next input replaced has no reader left.
                    if sink.push(CandidateBatch(rows)).await.is_ok() {
                        core.sleep_until(at).await;
                        let _ = sink.push(CandidateBatch(rest)).await;
                    }
                    sink.close();
                })
            });
            Ok(())
        }
    }

    #[test]
    fn an_immediate_search_keeps_the_page_until_a_matching_batch_or_a_final_empty_answer() {
        for layout in [Layout::List, Layout::Picker, Layout::Float] {
            let mut h = harness();
            let slot = start(&mut h, move || SessionSpec {
                layout: Some(layout),
                require_match: true,
                initial: Initial::Text(joined("first", "1").into()),
                ..SessionSpec::new("Search: ", Rc::new(Trickling(Category::Text, TRICKLE)))
            });
            h.advance(TRICKLE).settle();
            assert!(h.screen().contains("first-1"), "{}", h.screen());

            // Only the last batch matches. An intervening query can be superseded
            // before it yields a single row.
            set_input(&mut h, &joined("second", "3"));
            set_input(&mut h, &joined("third", "3"));
            assert!(h.screen().contains("first-1"), "{layout:?}: {}", h.screen());
            h.advance(TRICKLE).settle();
            assert!(h.screen().contains("third-3"), "{}", h.screen());
            assert!(!h.screen().contains("first-1"));

            set_input(&mut h, &joined("fourth", "9"));
            h.advance(TRICKLE).settle();
            assert!(
                !h.screen().contains("third-3"),
                "a final empty result clears the page"
            );
            set_input(&mut h, &joined("fifth", "1"));
            h.advance(TRICKLE).settle();
            set_input(&mut h, &joined("sixth", "3"));
            h.keys("RET");
            assert!(
                slot.borrow().is_none(),
                "the visible row cannot answer the new query"
            );
            h.advance(TRICKLE).settle();
            assert_eq!(chosen(&slot), "candidate sixth-3");
        }
    }

    #[test]
    fn filtering_a_running_search_keeps_the_page_without_accepting_a_stale_click() {
        let mut h = harness();
        let slot = start(&mut h, || SessionSpec {
            layout: Some(Layout::Picker),
            require_match: true,
            initial: Initial::Text(Arc::from("first")),
            ..SessionSpec::new("Search: ", Rc::new(Trickling(Category::Text, TRICKLE)))
        });
        assert!(h.screen().contains("first-1"), "{}", h.screen());
        // The filter changes while the source is still producing the same query's rows.
        set_input(&mut h, &joined("first", "3"));
        assert!(h.screen().contains("first-1"), "{}", h.screen());
        let stale = click(&h, "first-1");
        h.send(stale).advance(TRICKLE).settle();
        assert!(slot.borrow().is_none(), "the click must not submit either row");
        assert!(!h.screen().contains("first-1"), "{}", h.screen());
        let fresh = click(&h, "first-3");
        h.send(fresh).settle();
        assert_eq!(chosen(&slot), "candidate first-3");
    }

    #[test]
    fn indexing_a_stream_waits_for_the_last_batch() {
        let mut h = Harness::new(HarnessOpts {
            files: (1..=3)
                .map(|i| (format!("rows3-{i}.rs"), format!("fn symbol_{i}() {{}}\n")))
                .collect(),
            ..HarnessOpts::default()
        })
        .expect("an editor with three files");
        let dir = h.path("");
        set_option(&mut h, "prompt.layout", Value::from("list"));
        eval(
            &mut h,
            r#"ned.keymap.set("global", "<f9>", "prompt.index_files")"#,
        );
        let _slot = start(&mut h, move || SessionSpec {
            dir: Some(dir),
            initial: Initial::Text(Arc::from("rows3")),
            ..SessionSpec::new("Files: ", Rc::new(Trickling(Category::File, TRICKLE)))
        });
        assert!(h.screen().contains("rows3-2"));
        h.keys("<f9>");
        assert!(
            h.screen().contains("rows3-2"),
            "indexing keeps the unfinished picker open"
        );
        h.advance(TRICKLE);
        h.settle();
        assert!(
            !h.screen().contains("Files: "),
            "the complete selection has been handed to the index"
        );
        assert!(
            h.core()
                .read(|r| {
                    !ned_complete::symbol_index::SymbolIndex::of(r.editor())
                        .definitions("symbol_3")
                        .is_empty()
                })
                .expect("read the index"),
            "the final batch reached the project index"
        );
    }

    fn file_prompt(files: &[(&str, &str)]) -> Harness {
        // Wide enough for the project's path in any isolation directory and the candidates on its line.
        let mut h = Harness::new(HarnessOpts {
            cols: 160,
            files: files
                .iter()
                .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
                .collect(),
            ..HarnessOpts::default()
        })
        .expect("the harness starts");
        asking(&mut h, r#"ned.prompt.file{prompt = "File: "}"#);
        h
    }

    #[test]
    fn resuming_compare_files_restores_only_the_second_file_prompt() {
        let mut h = file_prompt(&[("old.txt", "before"), ("new.txt", "after")]);
        h.keys("M-x compare.files RET").settle();
        let first = prompt_input(&h);
        h.type_text("old.txt").keys("RET").settle();
        h.type_text("new").settle();
        let second = prompt_input(&h);
        assert!(second.ends_with("/new"), "{second}");
        assert_eq!(current(&mut h), Value::from("new.txt"));
        h.keys("C-g").keys("M-x picker.resume RET").settle();
        assert_eq!(prompt_input(&h), first);
        h.type_text("old.txt").keys("RET").settle();
        assert_eq!(prompt_input(&h), second);
        assert_eq!(current(&mut h), Value::from("new.txt"));
        h.keys("C-g");
    }

    #[test]
    fn an_abbreviated_directory_lists_every_batch() {
        let paths: Vec<_> = (0..65).map(|i| format!("module-{i}/file")).collect();
        let files: Vec<_> = paths.iter().map(|p| (p.as_str(), "")).collect();
        let mut h = file_prompt(&files);
        set_option(&mut h, "prompt.layout", Value::from("list"));
        h.keys("<f5>").type_text("mod/").settle();
        assert!(h.screen().contains("/65"), "{}", h.screen());
    }

    #[test]
    fn keys_typed_ahead_of_a_listing_act_on_it() {
        let mut h = file_prompt(&[("README.md", "# x\n"), ("src/main.rs", "\n")]);
        h.keys("<f5> R E A RET");
        let expected = h.path("README.md");
        assert_eq!(scratch(&h), format!("<{}>", ned_platform::path::shown(&expected)));
        // Both directories match `o`, so a stale listing would complete the wrong file.
        let mut h = file_prompt(&[("a/one.txt", "\n"), ("b/other.txt", "\n")]);
        h.keys("<f5> a /");
        h.keys("<backspace> <backspace> b / o TAB");
        let input = prompt_input(&h);
        assert!(input.ends_with("/b/other.txt"), "{input}");
        let mut h = harness();
        let slot = start(&mut h, grouped_echo);
        h.keys("a b c RET");
        assert_eq!(chosen(&slot), "candidate abc-0");
    }

    #[test]
    fn symlinks_complete_as_what_they_lead_to() {
        let mut h = file_prompt(&[("real.txt", "x\n"), ("sub/inner.txt", "\n")]);
        set_option(&mut h, "prompt.layout", Value::from("inline"));
        if !ned_platform::test_tools::symlink_or_skip("real.txt", h.path("link.txt")) {
            return;
        }
        ned_platform::test_tools::symlink("sub", h.path("ld")).expect("a link to a directory");
        ned_platform::test_tools::symlink("nowhere", h.path("dangling")).expect("a dangling link");
        h.keys("<f5>");
        let inline = inline_text(&h);
        assert!(
            inline.contains("link.txt") && !inline.contains("link.txt/"),
            "{inline}"
        );
        assert!(inline.contains("ld/"), "{inline}");
        assert!(
            inline.contains("dangling") && !inline.contains("dangling/"),
            "{inline}"
        );
        h.keys("l i n k RET");
        assert_eq!(
            scratch(&h),
            format!("<{}>", ned_platform::path::shown(&h.path("link.txt")))
        );
        asking_on(
            &mut h,
            "test.ask_dir",
            "<f6>",
            r#"ned.prompt.dir{prompt = "Dir: "}"#,
        );
        h.keys("<f6>");
        let dirs = inline_text(&h);
        let mut listed: Vec<_> = dirs.split_whitespace().collect();
        listed.sort_unstable();
        assert_eq!(listed, ["ld/", "sub/"]);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test thread makes the fixture's pipe before the editor runs"
    )]
    fn previews_never_read_pipes_or_devices() {
        if !ned_platform::test_tools::unix_only("A FIFO: Windows has no named pipes in the file system.") {
            return;
        }
        let mut h = Harness::new(HarnessOpts {
            files: vec![("a.txt".into(), "alpha\n".into())],
            ..HarnessOpts::default()
        })
        .expect("the harness starts");
        let (pipe, file) = (h.path("pipe"), h.path("a.txt"));
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        let slot = start(&mut h, move || {
            let at = |path: &std::path::Path| Target::Location {
                file: FileRef::Path(path.to_path_buf()),
                at: LocPos::Byte(0),
                end: None,
            };
            let candidates = vec![
                Candidate::new("pipe").with_target(at(&pipe)),
                Candidate::new("a.txt").with_target(at(&file)),
            ];
            SessionSpec {
                layout: Some(Layout::Picker),
                sort: ned_complete::session::SortOrder::Store,
                ..SessionSpec::new(
                    "Open: ",
                    Rc::new(StaticSource::new("x", Category::Location, candidates)),
                )
            }
        });
        h.advance(ned_complete::preview::DELAY);
        assert!(!h.buffer("picker-preview").is_empty());
        h.keys("<down>");
        h.advance(ned_complete::preview::DELAY);
        assert_eq!(previewed(&h), "preview: a.txt", "the file workers are free");
        h.keys("C-g");
        assert_eq!(chosen(&slot), "error Cancelled");
    }

    fn grouped() -> SessionSpec {
        let candidates = [("a1", "A"), ("b1", "B"), ("b2", "B"), ("c1", "C")]
            .iter()
            .map(|(text, group)| Candidate::new(*text).with_group(*group))
            .collect();
        SessionSpec {
            sort: ned_complete::session::SortOrder::Store,
            ..SessionSpec::new(
                "Grouped: ",
                Rc::new(StaticSource::new("grouped", Category::Text, candidates)),
            )
        }
    }

    #[test]
    fn previous_group_accepts_the_minimum_signed_prefix() {
        let mut h = harness();
        eval(
            &mut h,
            r#"ned.keymap.set("prompt", "<f8>", {cmd="completion.group_previous", prefix=-9223372036854775807-1})"#,
        );
        let slot = start(&mut h, grouped);
        h.keys("<f8> RET");
        assert_eq!(chosen(&slot), "candidate c1");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test thread writes the fixture's file and checks the answer"
    )]
    fn a_name_that_is_not_utf8_answers_with_its_file() {
        let mut h = harness();
        let name = ned_platform::test_tools::not_unicode("caf", ".txt");
        let file = h.path("").join(name);
        match std::fs::write(&file, "x\n") {
            // APFS rejects non-UTF-8 names with EILSEQ.
            Err(err) if err.raw_os_error() == Some(libc::EILSEQ) => {
                eprintln!("skipped: the file system refuses names that are not UTF-8 ({err})");
                return;
            }
            other => other.expect("written"),
        }
        let answer: Rc<RefCell<Option<std::path::PathBuf>>> = Rc::new(RefCell::new(None));
        let out = Rc::clone(&answer);
        h.run("test.file", move |core| async move {
            let asker = core
                .read(|r| Asker::focused(r.editor(), CancelToken::detached()))
                .expect("free")
                .expect("a frame");
            let spec = ned_core::command::ArgSpec::File {
                prompt: Arc::from("File: "),
                must_exist: false,
                dir_only: false,
            };
            if let Ok(ned_core::command::ArgValue::Path(path)) =
                ned_core::prompt::ask(&core, asker, &spec, None).await
            {
                *out.borrow_mut() = Some(path);
            }
        });
        h.keys("c a f RET");
        let answered = answer.borrow().clone().expect("a path");
        assert_eq!(answered, file, "the file, not its displayed name");
        assert!(answered.exists());

        eval(
            &mut h,
            r#"ned.keymap.set("picker", "<f9>", "act.at_point")
               ned.keymap.set("actions:file", "RET", "file.find")"#,
        );
        h.keys("M-x file.find RET")
            .type_text("caf")
            .settle()
            .keys("<f9> RET");
        assert!(h.update(|cx| cx.editor().buffers.visiting(&file).is_some()));
    }
}
