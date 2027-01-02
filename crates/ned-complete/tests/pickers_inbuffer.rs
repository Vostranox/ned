// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

#[path = "support/prompt.rs"]
mod prompt;

mod pickers {
    mod inbuffer {
        use crate::prompt::prompt_input;
        use std::cell::{Cell, RefCell};
        use std::path::Path;
        use std::rc::Rc;
        use std::sync::Arc;

        use ned_app::headless::{Harness, HarnessOpts};
        use ned_base::BufferId;
        use ned_complete::inbuffer::{Acceptance, CompletionProvider, CompletionRequest};
        use ned_complete::source::{Candidate, CandidateBatch, CandidateSink};
        use ned_core::buffer::{BufferKind, BufferSpec};
        use ned_core::runtime::feed::InputFeed;
        use ned_core::value::Value;
        use ned_lua::Vm;
        use ned_text::Text;

        const POPUP: &str = "completion-popup";

        fn harness(files: &[(&str, &str)]) -> Harness {
            let mut h = Harness::new(HarnessOpts {
                files: files
                    .iter()
                    .map(|(p, t)| ((*p).to_owned(), (*t).to_owned()))
                    .collect(),
                ..HarnessOpts::default()
            })
            .expect("the harness starts");
            eval(&mut h, r#"ned.keymap.set("global", "<f5>", "complete.at_point")"#);
            h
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

        fn buffer(h: &mut Harness, name: &str, dir: &Path, text: &str, mode: Option<&str>) -> BufferId {
            let (name, dir, text) = (name.to_owned(), dir.to_path_buf(), text.to_owned());
            let mode = mode.map(str::to_owned);
            h.update(move |cx| {
                let spec = BufferSpec::new(&name, BufferKind::Scratch)
                    .in_dir(dir)
                    .with_text(Text::from(text.as_str()));
                let b = cx.editor().create_buffer(spec);
                if let Some(mode) = mode {
                    let id = cx.editor().reg.modes.id(&mode).expect("the mode");
                    ned_core::mode::activate::set_major(cx, b, id).expect("a major mode");
                }
                b
            })
        }

        fn show_at_end(h: &mut Harness, b: BufferId) {
            h.update(move |cx| {
                let ed = cx.editor();
                let view = ed
                    .focused_frame()
                    .and_then(|f| ed.focused_view(f))
                    .expect("a window");
                ed.show_buffer(view, b);
                let end = ed.buffers.get(b).expect("the buffer").text().len();
                let v = ed.views.get_mut(view).expect("the window");
                let primary = v.sels.primary_index();
                v.sels.set(primary, ned_text::Selection::at(end));
            });
        }

        fn popup(h: &Harness) -> Option<Vec<String>> {
            let open = h
                .core()
                .read(|r| r.editor().buffers.by_name(POPUP).is_some())
                .expect("free");
            open.then(|| {
                h.buffer(POPUP)
                    .lines()
                    .map(|line| line.trim().to_owned())
                    .filter(|line| !line.is_empty())
                    .collect()
            })
        }

        fn text(h: &Harness, b: BufferId) -> String {
            h.core()
                .read(|r| {
                    let t = r.editor().buffers.get(b).expect("the buffer").text();
                    t.slice(0..t.len()).to_cow().into_owned()
                })
                .expect("free")
        }

        #[derive(Default)]
        struct Batches {
            sink: RefCell<Option<CandidateSink>>,
            moved: Cell<bool>,
        }
        impl CompletionProvider for Batches {
            fn name(&self) -> &str {
                "batches"
            }
            fn applies(&self, _: &ned_core::Editor, _: BufferId) -> bool {
                true
            }
            fn complete(
                &self,
                _: &mut ned_core::Cx<'_>,
                _: CompletionRequest,
                sink: CandidateSink,
            ) -> Result<(), ned_core::CmdError> {
                let first = vec![Candidate::new("counter"), Candidate::new("country")];
                assert!(sink.try_push(CandidateBatch(first)).is_ok());
                self.sink.replace(Some(sink));
                Ok(())
            }
            fn documentation(&self, ed: &ned_core::Editor, current: &Candidate) -> Option<String> {
                // The popup asks for documentation when a candidate becomes current.
                match current.text.as_ref() {
                    "counter" if !self.moved.replace(true) => {
                        ed.ext
                            .get::<InputFeed>()
                            .expect("input")
                            .keys("<down>")
                            .expect("next row");
                    }
                    "country" => {
                        if let Some(sink) = self.sink.take() {
                            assert!(sink.try_push(CandidateBatch(vec![Candidate::new("co")])).is_ok());
                            sink.close();
                        }
                    }
                    _ => {}
                }
                None
            }
        }

        fn register(h: &mut Harness, provider: Rc<dyn CompletionProvider>) {
            h.update(|cx| {
                let unit = cx.editor().units.open("test");
                let mut reg = ned_core::registry::Registrar::new(
                    cx.editor(),
                    unit,
                    ned_core::registry::OwnerClass::User,
                );
                ned_complete::inbuffer::define_provider(&mut reg, 400, provider).expect("provider");
            });
        }

        /// Hold the stream until the key under test or a queued quit ends completion.
        #[derive(Default)]
        struct Pending {
            initial: RefCell<Vec<Candidate>>,
            held: RefCell<Option<(CompletionRequest, CandidateSink)>>,
        }

        impl CompletionProvider for Pending {
            fn name(&self) -> &str {
                "pending"
            }
            fn applies(&self, _: &ned_core::Editor, _: BufferId) -> bool {
                true
            }
            fn anchor(&self, ed: &ned_core::Editor, buffer: BufferId, pos: usize) -> Option<usize> {
                let text = ed.buffers.get(buffer)?.text();
                Some(text.line_range(text.line_of(pos)).start)
            }
            fn complete(
                &self,
                _: &mut ned_core::Cx<'_>,
                req: CompletionRequest,
                sink: CandidateSink,
            ) -> Result<(), ned_core::CmdError> {
                let initial = self.initial.take();
                if initial.is_empty() {
                    self.held.replace(Some((req, sink)));
                } else {
                    assert!(sink.try_push(CandidateBatch(initial)).is_ok());
                    sink.close();
                }
                Ok(())
            }
        }

        #[test]
        fn keys_reach_the_buffer_before_the_first_completion_batch() {
            for key in ["RET", "TAB", "<down>"] {
                let mut h = harness(&[]);
                register(&mut h, Rc::new(Pending::default()));
                eval(
                    &mut h,
                    &format!("ned.keymap.set('global', '{key}', 'move.buffer_start')"),
                );
                h.type_text("co").keys(&format!("<f5> {key} C-g")).type_text("x");
                assert_eq!(h.buffer("scratch"), "xco", "{key}");
            }
        }

        #[test]
        fn quit_cancels_completion_before_the_first_batch() {
            let mut h = harness(&[]);
            let pending = Rc::new(Pending::default());
            register(&mut h, pending.clone());
            h.type_text("co").keys("<f5> C-g");
            let (req, _) = pending.held.take().expect("request");
            assert!(req.cancel.is_cancelled());
        }

        #[test]
        fn pending_completion_leaves_binding_arguments_and_shift_selection_intact() {
            let mut h = harness(&[]);
            register(&mut h, Rc::new(Pending::default()));
            h.type_text("co\nnext");
            eval(
                &mut h,
                r#"ned.command.define("test.argument", {
                     doc = "Record the supplied argument.",
                     args = { { text = "Value: " } },
                     run = function(cx, value) supplied = { value, cx.prefix } end,
                   })
                   ned.keymap.set("global", "TAB", { cmd = "test.argument", args = { "bound" }, prefix = 3 })
                   ned.view.current():set_selections({2})"#,
            );
            h.keys("<f5> TAB C-g");
            eval(&mut h, "assert(supplied[1] == 'bound' and supplied[2] == 3)");
            h.keys("<f5> S-<down>");
            h.update(|cx| {
                let ed = cx.editor();
                let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
                ed.flush(ed.views[view].buffer);
                let sels = &ed.views[view].sels;
                assert!(sels.region.is_active());
                assert_eq!(sels.primary().range(), Some(2..5));
            });
        }

        #[test]
        fn popup_keys_stay_active_while_the_next_directory_loads() {
            for key in ["RET", "TAB", "<down>"] {
                let mut h = harness(&[]);
                let pending = Rc::new(Pending {
                    initial: RefCell::new(vec![Candidate::new("mod/"), Candidate::new("more/")]),
                    ..Pending::default()
                });
                register(&mut h, pending.clone());
                let shell = key == "RET";
                if shell {
                    shell_prompt(&mut h);
                } else {
                    eval(
                        &mut h,
                        &format!("ned.keymap.set('global', '{key}', 'move.buffer_start')"),
                    );
                }
                h.type_text("cat src/mo").keys("<f5>");
                assert!(popup(&h).is_some());
                if shell {
                    h.keys("d / RET");
                    assert_eq!(prompt_input(&h), "cat src/mod/");
                } else {
                    h.keys(&format!("d / {key} C-g"));
                    h.type_text("x");
                    assert_eq!(h.buffer("scratch"), "cat src/mod/x", "{key}");
                }
                let (req, _) = pending.held.take().expect("next listing");
                assert!(req.prefix.is_empty() && req.cancel.is_cancelled());
            }
        }

        #[test]
        fn enter_keeps_the_highlighted_completion_when_a_better_match_arrives() {
            let mut h = harness(&[]);
            register(&mut h, Rc::new(Batches::default()));
            let dir = h.path("");
            let b = buffer(&mut h, "words", &dir, "co", None);
            show_at_end(&mut h, b);
            h.keys("<f5>");
            assert!(popup(&h).expect("popup").iter().any(|item| item == "co"));
            h.keys("RET");
            assert_eq!(text(&h, b), "country");
        }

        #[test]
        fn enter_keeps_the_word_selected_while_a_retry_is_pending() {
            struct Retry(RefCell<Option<CandidateSink>>);

            fn row(name: &'static str) -> Candidate {
                Candidate::new(name).with_key(name)
            }

            impl CompletionProvider for Retry {
                fn name(&self) -> &str {
                    "retry"
                }
                fn applies(&self, _: &ned_core::Editor, _: BufferId) -> bool {
                    true
                }
                fn complete(
                    &self,
                    cx: &mut ned_core::Cx<'_>,
                    req: CompletionRequest,
                    sink: CandidateSink,
                ) -> Result<(), ned_core::CmdError> {
                    if req.prefix.len() == 2 {
                        req.mark_incomplete();
                        assert!(
                            sink.try_push(CandidateBatch(vec![row("counter"), row("country")]))
                                .is_ok()
                        );
                        sink.close();
                    } else {
                        self.0.replace(Some(sink));
                        cx.editor()
                            .ext
                            .get::<InputFeed>()
                            .expect("input")
                            .keys("<down>")
                            .expect("move");
                    }
                    Ok(())
                }
                fn documentation(&self, _: &ned_core::Editor, current: &Candidate) -> Option<String> {
                    if &*current.text == "country"
                        && let Some(sink) = self.0.take()
                    {
                        let rows = vec![row("courage"), row("counter"), row("country")];
                        assert!(sink.try_push(CandidateBatch(rows)).is_ok());
                        sink.close();
                    }
                    None
                }
            }
            let mut h = harness(&[]);
            register(&mut h, Rc::new(Retry(RefCell::default())));
            h.type_text("co").keys("<f5>").type_text("u");
            assert_eq!(popup(&h).expect("reply"), ["courage", "counter", "country"]);
            h.keys("RET");
            assert_eq!(h.buffer("scratch"), "country");
        }

        fn full_word_list(tail: &str) -> (Harness, BufferId) {
            use std::fmt::Write;

            let mut h = harness(&[]);
            let dir = h.path("");
            let mut words = String::from("itemZebra ");
            for i in 0..5000 {
                write!(words, "item{i:04} ").expect("write to string");
            }
            words.push_str(tail);
            let b = buffer(&mut h, "notes", &dir, &words, None);
            show_at_end(&mut h, b);
            h.keys("<f5>");
            assert!(popup(&h).is_some());
            (h, b)
        }

        #[test]
        fn narrowing_a_full_word_list_finds_words_beyond_the_limit() {
            let (mut h, _) = full_word_list("item");
            h.type_text("Z");
            assert_eq!(popup(&h).expect("narrowed popup"), ["itemZebra"]);
        }

        #[test]
        fn a_retry_keeps_an_exact_match_ahead_of_longer_words() {
            let (mut h, b) = full_word_list("itemA itemAB item");
            h.type_text("A");
            assert_eq!(popup(&h).expect("narrowed popup"), ["itemA", "itemAB"]);
            h.keys("RET");
            assert!(text(&h, b).ends_with(" itemA"));
        }

        #[test]
        fn a_second_filter_still_completes_the_whole_input() {
            let (mut h, b) = full_word_list("item");
            h.keys("M-SPC").type_text("4999");
            assert_eq!(popup(&h).expect("second filter"), ["item4999"]);
            h.keys("RET");
            assert!(text(&h, b).ends_with(" item4999"));
        }

        #[test]
        fn a_second_filter_is_removed_even_at_an_unrelated_cursor() {
            let mut h = harness(&[]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "itemOne itemTwo\nitem\nother\nitem", None);
            show_at_end(&mut h, b);
            eval(
                &mut h,
                "ned.view.current():set_selections({20, 26, 31}, {primary = 3})",
            );
            h.keys("<f5>").keys("M-SPC").type_text("Two");
            let filtered = text(&h, b);
            assert_eq!(filtered, "itemOne itemTwo\nitem Two\nother Two\nitem Two");
            h.keys("RET");
            assert_eq!(text(&h, b), "itemOne itemTwo\nitemTwo\nother\nitemTwo");
            h.keys("C-/");
            assert_eq!(text(&h, b), filtered);
        }

        #[test]
        fn a_case_sensitive_index_retry_keeps_smart_case_matches() {
            use ned_complete::symbol_index::{Symbol, SymbolAt, SymbolIndex, SymbolSource};

            let mut h = harness(&[]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "get", Some("rust"));
            show_at_end(&mut h, b);
            let path: Arc<Path> = Arc::from(h.path("other.rs"));
            h.update(|cx| {
                let ed = cx.editor();
                let rust = ed.reg.modes.id("rust").expect("rust");
                let lang = ned_core::syntax::languages::mode_language(ed, rust).expect("language");
                let names = std::iter::once("getUser".to_owned()).chain((0..500).map(|i| format!("getz{i}")));
                let symbols = names
                    .enumerate()
                    .map(|(pos, name)| Symbol {
                        name: name.into(),
                        kind: "function".into(),
                        container: Arc::from([]),
                        at: SymbolAt::File {
                            path: Arc::clone(&path),
                            pos,
                        },
                        source: SymbolSource::Indexed,
                    })
                    .collect();
                SymbolIndex::of(ed).set_file(path, lang, symbols);
            });
            h.keys("<f5>").type_text("u");
            assert_eq!(popup(&h).expect("indexed match"), ["getUser"]);
            h.keys("RET");
            assert_eq!(text(&h, b), "getUser");
        }

        fn accept_dbg(inline: bool) -> (Harness, BufferId) {
            let mut h = harness(&[]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, " // keep", Some("rust"));
            show_at_end(&mut h, b);
            eval(
                &mut h,
                r#"ned.snippet.define{ mode = "rust", key = "dbgv", body = "dbg!(${1:value})$0" }
                   ned.view.current():set_selections({0})
                   ned.kill.new("count")"#,
            );
            if inline {
                eval(&mut h, r#"ned.opt.completion.auto = "inline""#);
            }
            h.type_text("dbg");
            if !inline {
                h.keys("<f5>");
            }
            h.settle();
            h.keys("TAB");
            assert_eq!(text(&h, b), "dbg!(value) // keep", "inline = {inline}");
            (h, b)
        }

        #[test]
        fn yanking_after_snippet_completion_replaces_the_first_default() {
            for inline in [false, true] {
                let (mut h, b) = accept_dbg(inline);
                h.keys("C-y");
                assert_eq!(text(&h, b), "dbg!(count) // keep", "inline = {inline}");
            }
        }

        #[test]
        fn leaving_a_completed_field_ends_its_selection() {
            let (mut h, b) = accept_dbg(false);
            h.keys("<end> x");
            assert_eq!(text(&h, b), "dbg!(value) // keepx");
        }

        #[test]
        fn undo_after_snippet_completion_restores_the_prefix() {
            for inline in [false, true] {
                let (mut h, b) = accept_dbg(inline);
                h.keys("C-/");
                assert_eq!(text(&h, b), "dbg // keep", "inline = {inline}");
            }
        }

        #[test]
        fn selecting_the_field_again_requests_region_undo() {
            let (mut h, b) = accept_dbg(false);
            h.keys("S-<left> S-<right> C-/");
            assert_eq!(text(&h, b), "dbg!(value) // keep");
            assert_eq!(
                h.echo().as_deref(),
                Some("No further undo information for region")
            );
        }

        #[test]
        fn snippet_completion_selects_only_the_multiline_field() {
            let mut h = harness(&[]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "dbg\nzz", Some("rust"));
            show_at_end(&mut h, b);
            eval(
                &mut h,
                r#"ned.snippet.define{ mode = "rust", key = "dbgv", body = "dbg!(${1:a\nb})$0" }
                   ned.view.current():set_selections({{head = 3, mark = 0}, {head = 6, mark = 4}},
                       {region = "active"})
                   ned.kill.new("count")"#,
            );
            h.keys("C-x SPC <f5>");
            h.keys("TAB C-y");
            assert_eq!(text(&h, b), "dbg!(count)\nzzcount");
        }

        #[test]
        fn accepting_a_word_completes_matching_cursors_and_leaves_them_at_the_ends() {
            let mut h = harness(&[]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "print\npr\npr\nzz", None);
            show_at_end(&mut h, b);
            eval(
                &mut h,
                r#"ned.view.current():set_selections({8, 11, {head = 14, mark = 12}},
                       {primary = 2, region = "active"})"#,
            );
            h.keys("<f5>");
            h.keys("TAB").type_text("!");
            assert_eq!(text(&h, b), "print\nprint!\nprint!\nzz!");
        }

        #[test]
        fn a_unicode_suffix_and_an_overlapping_cursor_are_counted_once() {
            let mut h = harness(&[]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "résumé\nrésmé\nréé\nz", None);
            show_at_end(&mut h, b);
            // r|és|mé has two cursors in one symbol. The second owns the completion.
            eval(
                &mut h,
                "ned.view.current():set_selections({10, 13, 20, 24}, {primary = 2})",
            );
            h.keys("<f5>").keys("TAB").type_text("!");
            assert_eq!(text(&h, b), "résumé\nrésumé!\nrésumé!\nz!");
        }

        #[test]
        fn completing_a_file_reuses_the_extension_but_skips_a_different_name() {
            let mut h = harness(&[("src/módèle.txt", "")]);
            let dir = h.path("");
            let original = "src/m.txt\nsrc/mó.txt\nsrc/more.txt\nother/m";
            let b = buffer(&mut h, "notes", &dir, original, None);
            show_at_end(&mut h, b);
            eval(
                &mut h,
                "ned.view.current():set_selections({5, 17, 27, 42}, {primary = 2})",
            );
            h.keys("<f5>").keys("TAB");
            assert_eq!(
                text(&h, b),
                "src/módèle.txt\nsrc/módèle.txt\nsrc/more.txt\nother/m"
            );
            h.keys("C-/");
            assert_eq!(text(&h, b), original);
        }

        #[test]
        fn a_directory_reuses_the_slash_and_keeps_the_next_component() {
            let mut h = harness(&[("src/subdir/test", ""), ("src/subtree/test", "")]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "src/su/test\nsrc/subdir/test", None);
            show_at_end(&mut h, b);
            eval(
                &mut h,
                "ned.view.current():set_selections({6, 16, 18}, {primary = 3})",
            );
            h.keys("<f5>").keys("M-TAB").keys("M-TAB");
            assert_eq!(text(&h, b), "src/sub/test\nsrc/subdir/test");
            h.keys("TAB").type_text("!");
            assert_eq!(text(&h, b), "src/subdir/!test\nsrc/subdir/!test");
        }

        #[test]
        fn an_existing_filename_can_contain_a_space() {
            let mut h = harness(&[("src/mixed name.txt", "")]);
            let dir = h.path("");
            let b = buffer(
                &mut h,
                "notes",
                &dir,
                "src/mixed name.txt\nsrc/mix name.txt",
                None,
            );
            show_at_end(&mut h, b);
            eval(
                &mut h,
                "ned.view.current():set_selections({7, 26}, {primary = 1})",
            );
            h.keys("<f5>").keys("TAB").type_text("!");
            assert_eq!(text(&h, b), "src/mixed name.txt!\nsrc/mixed name.txt!");
        }

        #[test]
        fn the_shared_prefix_can_advance_without_duplicating_a_filename() {
            let mut h = harness(&[("src/shared1", ""), ("src/shared2", "")]);
            let dir = h.path("");
            let original = "src/shared1\nsrc/sh1";
            let b = buffer(&mut h, "notes", &dir, original, None);
            show_at_end(&mut h, b);
            eval(
                &mut h,
                "ned.view.current():set_selections({6, 18}, {primary = 1})",
            );
            h.keys("<f5>").keys("M-TAB");
            assert_eq!(text(&h, b), original);
            assert_eq!(popup(&h).expect("still open"), ["shared1", "shared2"]);
            h.keys("TAB").type_text("!");
            assert_eq!(text(&h, b), "src/shared1!\nsrc/shared1!");
        }

        #[test]
        fn a_path_completion_keeps_the_popup_and_only_uses_its_own_directory() {
            let mut h = harness(&[("src/model.rs", ""), ("src/module.rs", "")]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "src/m\nlib/m\nsrc/mo\nsrc/m", None);
            show_at_end(&mut h, b);
            eval(
                &mut h,
                "ned.view.current():set_selections({5, 11, 18, 24}, {primary = 3})",
            );
            h.keys("<f5>").keys("M-TAB");
            assert_eq!(text(&h, b), "src/mod\nlib/m\nsrc/mod\nsrc/mod");
            assert_eq!(popup(&h).expect("still open"), ["model.rs", "module.rs"]);
            h.keys("TAB").type_text("!");
            assert_eq!(text(&h, b), "src/model.rs!\nlib/m!\nsrc/model.rs!\nsrc/model.rs!");
        }

        #[test]
        fn a_shared_prefix_respects_the_directory_only_when_a_path_contributes() {
            for (file, expected) in [
                ("src/module.rs", "src/mod\nlib/mo\nsrc/mod"),
                ("src/other.rs", "src/mode\nlib/mode\nsrc/mode"),
            ] {
                let mut h = harness(&[(file, "")]);
                let dir = h.path("");
                let b = buffer(&mut h, "notes", &dir, "src/mo\nlib/mo\nsrc/mo", None);
                show_at_end(&mut h, b);
                eval(
                    &mut h,
                    r#"ned.snippet.define{ key = "model", body = "one" }
                       ned.snippet.define{ key = "modern", body = "two" }
                       ned.view.current():set_selections({6, 13, 20}, {primary = 3})"#,
                );
                h.keys("<f5>").keys("M-TAB");
                assert_eq!(text(&h, b), expected, "{file}");
            }
        }

        #[test]
        fn inline_acceptance_keeps_matching_unicode_cursors() {
            let mut h = harness(&[]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "résumé\nr\nr", None);
            show_at_end(&mut h, b);
            eval(
                &mut h,
                r#"
                ned.opt.completion.auto = "inline"
                ned.view.current():set_selections({10, 12}, {primary = 2})
            "#,
            );
            h.type_text("és").settle();
            h.keys("TAB").type_text("!");
            assert_eq!(text(&h, b), "résumé\nrésumé!\nrésumé!");
        }

        #[test]
        fn completing_a_path_leaves_identifiers_at_other_cursors_alone() {
            let mut h = harness(&[("src/mod.rs", "")]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "src/mo\nmo\nm", None);
            show_at_end(&mut h, b);
            eval(
                &mut h,
                "ned.view.current():set_selections({6, 9, 11}, {primary = 1})",
            );
            h.keys("<f5>");
            assert_eq!(popup(&h).expect("path completion"), ["mod.rs"]);
            h.keys("TAB");
            assert_eq!(text(&h, b), "src/mod.rs\nmo\nm");
        }

        #[test]
        fn accepting_a_word_keeps_point_and_mark_in_the_other_split() {
            use ned_core::view::{Axis, ops};
            use ned_text::Selection;

            let mut h = harness(&[]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "counter\nco", None);
            show_at_end(&mut h, b);
            let marked = Selection {
                mark: Some(0),
                ..Selection::at(8)
            };
            let (here, other) = h.update(|cx| {
                let ed = cx.editor();
                let here = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
                let other = ops::split(cx, here, Axis::Vertical, true, None).expect("split");
                cx.editor().views[other].sels.set(0, marked);
                (here, other)
            });
            h.keys("<f5>");
            h.keys("TAB");
            assert_eq!(text(&h, b), "counter\ncounter");
            h.update(|cx| {
                let ed = cx.editor();
                ed.flush(b);
                assert_eq!(*ed.views[here].sels.primary(), Selection::at(15));
                assert_eq!(*ed.views[other].sels.primary(), marked);
            });
        }

        #[test]
        fn popup_and_inline_keys_only_apply_in_the_requesting_window() {
            for inline in [false, true] {
                let mut h = harness(&[]);
                let dir = h.path("");
                let a = buffer(&mut h, "first", &dir, "counter co", None);
                show_at_end(&mut h, a);
                if inline {
                    eval(&mut h, r#"ned.opt.completion.auto = "inline""#);
                    h.type_text("u").settle();
                    assert_eq!(row_of(&h, "counter cou"), "counter counter");
                } else {
                    h.keys("<f5>");
                    assert!(popup(&h).is_some());
                }
                let b = buffer(&mut h, "second", &dir, "", None);
                h.update(|cx| {
                    let ed = cx.editor();
                    let frame = ed.create_frame(b, (640, 480), 1.0);
                    assert!(ned_core::server::focus_frame(ed, frame));
                });
                if inline {
                    h.keys("TAB");
                    assert!(!text(&h, b).is_empty(), "the second window indents");
                } else {
                    h.keys("RET");
                    assert_eq!(text(&h, b), "\n");
                }
            }
        }

        #[test]
        fn accepting_after_a_slash_cannot_insert_a_name_from_the_old_directory() {
            let mut h = harness(&[("src/main.rs", ""), ("src/mod/x.rs", "")]);
            let dir = h.path("");
            let b = buffer(&mut h, "notes", &dir, "src/m", None);
            show_at_end(&mut h, b);
            h.keys("<f5> o d");
            assert_eq!(popup(&h).expect("popup"), ["mod/"]);
            h.keys("/ TAB");
            assert!(matches!(text(&h, b).as_str(), "src/mod/" | "src/mod/x.rs"));
        }

        #[test]
        fn changing_only_the_directory_requests_its_names() {
            for with_snippets in [false, true] {
                let mut h = harness(&[("src/main.rs", ""), ("lib/more.rs", "")]);
                if with_snippets {
                    eval(&mut h, r#"ned.snippet.define{ key = "mine", body = "my()" }"#);
                }
                let dir = h.path("");
                let b = buffer(&mut h, "notes", &dir, "src/m", None);
                show_at_end(&mut h, b);
                h.keys("<f5>");
                assert!(popup(&h).expect("popup").iter().any(|row| row == "main.rs"));
                h.update(|cx| {
                    cx.edit(b).expect("edit").replace(0..3, "lib").expect("directory");
                });
                h.keys("<down>");
                let rows = popup(&h).expect("new listing");
                assert!(rows.iter().any(|row| row == "more.rs"));
                assert!(!rows.iter().any(|row| row == "main.rs"));
                if !with_snippets {
                    h.keys("RET");
                    assert_eq!(text(&h, b), "lib/more.rs");
                }
            }
        }

        fn shell_prompt(h: &mut Harness) {
            eval(h, r#"ned.opt.prompt.completion_ui = "popup""#);
            h.run("test.shell", |core| async move {
                let asker = core
                    .read(|r| ned_core::prompt::Asker::focused(r.editor(), ned_base::CancelToken::detached()))
                    .expect("free")
                    .expect("a frame");
                let spec = ned_core::command::ArgSpec::Text {
                    prompt: Arc::from("Shell command: "),
                    history: None,
                    initial: ned_core::command::Initial::Empty,
                };
                let shell = ned_core::prompt::SHELL_MAP;
                let _ = ned_core::prompt::ask_with_map(&core, asker, &spec, None, shell).await;
            });
        }

        #[test]
        fn shell_completion_quotes_the_literal_file_even_with_a_glob_match_beside_it() {
            let mut h = harness(&[("item[1].txt", "chosen"), ("item1.txt", "other")]);
            eval(&mut h, r#"ned.opt.shell.program = "sh""#);
            shell_prompt(&mut h);
            h.type_text("cat item").keys("TAB");
            h.type_text("[").keys("TAB");
            assert_eq!(prompt_input(&h), "cat 'item[1].txt' ");
            h.keys("C-g");
        }

        #[test]
        fn a_shell_prompt_quotes_a_file_for_the_configured_shell() {
            let mut h = harness(&[("My Notes.txt", ""), ("Joe's Notes.txt", "")]);
            for (program, typed, expected) in [
                ("cmd.exe", "type My", "type \"My Notes.txt\" "),
                ("pwsh", "cat My", "cat 'My Notes.txt' "),
                ("powershell.exe", "cat \"My", "cat \"My Notes.txt\" "),
                ("nu", "cat 'Joe", "cat \"Joe's Notes.txt\" "),
            ] {
                eval(&mut h, &format!(r#"ned.opt.shell.program = "{program}""#));
                shell_prompt(&mut h);
                eval(&mut h, r#"ned.opt.prompt.completion_ui = "list""#);
                h.type_text(typed).keys("TAB");
                assert_eq!(prompt_input(&h), expected, "{program}");
                h.keys("C-g");
            }
        }

        #[test]
        fn the_origin_sets_the_shell_and_the_prompt_sets_the_directory() {
            use ned_core::prompt::{Asker, SHELL_MAP, dir_pivot};

            let mut h = harness(&[("project/.project", ""), ("work/My Docs/one file.txt", "")]);
            let project = h.path("project");
            let b = buffer(&mut h, "notes", &project, "", None);
            show_at_end(&mut h, b);
            eval(
                &mut h,
                &format!(
                    r#"ned.opt.prompt.completion_ui = "popup"
                       ned.opt.shell.program = "sh"
                       ned.option.set("shell.program", "cmd.exe", {{ project = {:?} }})"#,
                    ned_platform::path::shown(&project)
                ),
            );
            let root = h.path("");
            h.run("test.shell", move |core| async move {
                let asker = core
                    .read(|r| Asker::focused(r.editor(), ned_base::CancelToken::detached()))
                    .expect("free")
                    .expect("a frame");
                let prompt = dir_pivot::DirPrompt {
                    what: "Shell command",
                    history: ned_core::shell::SHELL_HISTORY,
                    map: SHELL_MAP,
                };
                let _ = dir_pivot::read(&core, asker, prompt, project, root, |_| String::new()).await;
            });
            h.type_text(r"type work\My").keys("TAB");
            assert_eq!(prompt_input(&h), "type \"work\\My Docs/");
            h.keys("TAB");
            assert_eq!(prompt_input(&h), "type \"work\\My Docs/one file.txt\" ");
            h.keys("C-g");
        }

        struct MovePoint;

        impl CompletionProvider for MovePoint {
            fn name(&self) -> &str {
                "move-point"
            }

            fn applies(&self, _: &ned_core::Editor, _: BufferId) -> bool {
                true
            }

            fn complete(
                &self,
                _: &mut ned_core::Cx<'_>,
                _: CompletionRequest,
                sink: CandidateSink,
            ) -> Result<(), ned_core::CmdError> {
                assert!(
                    sink.try_push(CandidateBatch(vec![Candidate::new("echo")]))
                        .is_ok()
                );
                sink.close();
                Ok(())
            }

            fn complete_listed(
                &self,
                cx: &mut ned_core::Cx<'_>,
                req: CompletionRequest,
                sink: CandidateSink,
            ) -> Result<(), ned_core::CmdError> {
                // Simulate point moving while the child prompt waits for its reply.
                cx.editor().views[req.view].sels = ned_text::SelectionSet::new(req.prefix.start);
                self.complete(cx, req, sink)
            }
        }

        #[test]
        fn a_child_prompt_never_inserts_a_reply_for_the_point_left_behind() {
            let mut h = harness(&[]);
            register(&mut h, Rc::new(MovePoint));
            shell_prompt(&mut h);
            eval(&mut h, r#"ned.opt.prompt.completion_ui = "list""#);
            h.type_text("ech");
            h.keys("TAB");
            assert_eq!(prompt_input(&h), "ech");
            h.keys("C-g");
        }

        fn row_of(h: &Harness, typed: &str) -> String {
            let screen = h.screen().replace('·', " ");
            screen
                .lines()
                .find_map(|row| Some(row[row.find(typed)?..].trim_end().to_owned()))
                .unwrap_or_default()
        }

        struct Waiting;

        impl CompletionProvider for Waiting {
            fn name(&self) -> &str {
                "waiting"
            }

            fn applies(&self, _: &ned_core::Editor, _: BufferId) -> bool {
                true
            }

            fn complete(
                &self,
                _: &mut ned_core::Cx<'_>,
                _: CompletionRequest,
                sink: CandidateSink,
            ) -> Result<(), ned_core::CmdError> {
                assert!(
                    sink.try_push(CandidateBatch(vec![Candidate::new("counter")]))
                        .is_ok()
                );
                sink.close();
                Ok(())
            }

            fn accept(
                &self,
                cx: &mut ned_core::Cx<'_>,
                req: &CompletionRequest,
                candidate: &Candidate,
            ) -> Result<Acceptance, ned_core::CmdError> {
                let (core, req, candidate) = (cx.core(), req.clone(), candidate.clone());
                Ok(Acceptance::Waits(Box::pin(async move {
                    core.services()
                        .clock
                        .sleep(std::time::Duration::from_millis(100))
                        .await;
                    core.update(|cx| ned_complete::inbuffer::insert_candidate(cx, &req, &candidate))?
                })))
            }
        }

        fn waiting_for_a_filtered_completion() -> (Harness, BufferId) {
            let mut h = harness(&[]);
            register(&mut h, Rc::new(Waiting));
            let dir = h.path("");
            let b = buffer(&mut h, "words", &dir, "co\nreal", None);
            show_at_end(&mut h, b);
            eval(&mut h, "ned.view.current():set_selections({2,7})");
            h.keys("<f5>").keys("M-SPC").type_text("ter").keys("TAB");
            assert_eq!(text(&h, b), "co ter\nreal ter");
            (h, b)
        }

        #[test]
        fn a_delayed_completion_never_deletes_text_that_shifted_into_a_filter() {
            let (mut h, b) = waiting_for_a_filtered_completion();
            // The old secondary filter range 11..15 now covers the word "real".
            h.update(|cx| cx.edit(b).expect("writable").insert(7, "abcd").expect("insert"));
            h.advance(std::time::Duration::from_millis(100));
            assert_eq!(text(&h, b), "co ter\nabcdreal ter");
        }

        #[test]
        fn a_delayed_completion_can_clean_a_filter_without_its_cursor() {
            let (mut h, b) = waiting_for_a_filtered_completion();
            h.update(|cx| {
                let ed = cx.editor();
                let view = ed.view_showing(b).expect("a window");
                ed.views[view].sels = ned_text::SelectionSet::new(6);
            });
            h.advance(std::time::Duration::from_millis(100));
            assert_eq!(text(&h, b), "counter\nreal");
            h.type_text("!");
            assert_eq!(text(&h, b), "counter!\nreal");
        }

        fn waiting_for_a_word(primary: usize) -> (Harness, BufferId) {
            let mut h = harness(&[]);
            register(&mut h, Rc::new(Waiting));
            let dir = h.path("");
            let b = buffer(&mut h, "words", &dir, "co\nco\nco", None);
            show_at_end(&mut h, b);
            eval(
                &mut h,
                &format!("ned.view.current():set_selections({{2,5}}, {{primary={primary}}})"),
            );
            h.keys("<f5>").keys("TAB");
            assert_eq!(text(&h, b), "co\nco\nco");
            (h, b)
        }

        #[test]
        fn a_delayed_word_only_completes_the_original_destinations() {
            for (cursor, to, result) in [(1, 8, "counter!\nco\nco!"), (0, 1, "c!o\nco!\nco")] {
                let (mut h, b) = waiting_for_a_word(1);
                // Move the secondary to an identical prefix, or the primary
                // backwards inside its old prefix. Neither move changes the text.
                h.update(|cx| {
                    let ed = cx.editor();
                    let view = ed.view_showing(b).expect("a window");
                    ed.views[view].sels.set(cursor, ned_text::Selection::at(to));
                });
                h.advance(std::time::Duration::from_millis(100));
                h.type_text("!");
                assert_eq!(text(&h, b), result);
            }
        }

        #[test]
        fn a_delayed_word_follows_only_an_untouched_prefix() {
            for (range, value, result) in [
                (0..0, "x ", "x co\ncounter\nco"),
                (3..3, "x ", "co\nx co\nco"),
                (4..4, "x", "co\ncxo\nco"),
                (5..5, "!", "co\nco!\nco"),
                (3..5, "xy", "co\nxy\nco"),
            ] {
                let (mut h, b) = waiting_for_a_word(2);
                let point = 5 + value.len() - range.len();
                h.update(|cx| {
                    cx.edit(b)
                        .expect("writable")
                        .replace(range, value)
                        .expect("change");
                    let ed = cx.editor();
                    ed.flush(b);
                    let view = ed.view_showing(b).expect("a window");
                    // Even the mapped point can now be at a different word.
                    ed.views[view].sels.set(1, ned_text::Selection::at(point));
                });
                h.advance(std::time::Duration::from_millis(100));
                assert_eq!(text(&h, b), result);
            }
        }

        #[test]
        fn keys_typed_while_an_acceptance_waits_come_after_its_text() {
            for how in ["popup", "inline", "prompt list", "prompt popup"] {
                let mut h = harness(&[]);
                register(&mut h, Rc::new(Waiting));
                let prompt = how.starts_with("prompt");
                let dir = h.path("");
                let b = buffer(&mut h, "words", &dir, "co", None);
                show_at_end(&mut h, b);
                match how {
                    "popup" => {
                        h.keys("<f5>");
                    }
                    "inline" => {
                        eval(&mut h, r#"ned.opt.completion.auto = "inline""#);
                        h.type_text("u");
                        h.settle();
                    }
                    _ => {
                        shell_prompt(&mut h);
                        if how == "prompt list" {
                            eval(&mut h, r#"ned.opt.prompt.completion_ui = "list""#);
                        }
                        h.type_text("co");
                    }
                }
                let read = |h: &Harness| if prompt { prompt_input(h) } else { text(h, b) };
                let typed = if how == "inline" { "cou" } else { "co" };
                assert_eq!(read(&h), typed, "{how}");
                h.keys("TAB");
                h.type_text("!");
                assert_eq!(read(&h), typed, "{how}: the key waits");
                h.advance(std::time::Duration::from_millis(100));
                assert_eq!(read(&h), "counter!", "{how}");
                if prompt {
                    h.keys("C-g");
                }
            }
        }
    }
}
