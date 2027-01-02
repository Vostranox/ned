// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

#[path = "support/list.rs"]
mod list;
#[path = "support/option.rs"]
mod option;
#[path = "support/prompt.rs"]
mod prompt;

mod pickers {
    use super::list::rows;
    use super::option::set_option;
    use super::prompt::prompt_input;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use ned_app::assemble::ServiceOverrides;
    use ned_app::headless::{Harness, HarnessOpts};
    use ned_base::BufferId;
    use ned_core::buffer::{BufferKind, BufferProps, BufferSpec, Visibility};
    use ned_core::value::Value;
    use ned_core::view::{Axis, ops};
    use ned_lua::Vm;
    use ned_store::schema::bookmarks::{Bookmark, BookmarkPos, Bookmarks};
    use ned_store::schema::recent::{RecentFiles, RecentRecord};
    use ned_text::{SelectionSet, Text};

    fn harness(files: &[(&str, &str)]) -> Harness {
        harness_with(files, ServiceOverrides::default())
    }

    fn harness_with(files: &[(&str, &str)], services: ServiceOverrides) -> Harness {
        let mut all: Vec<(String, String)> = vec![(".project".into(), String::new())];
        all.extend(files.iter().map(|(p, t)| ((*p).to_owned(), (*t).to_owned())));
        let mut h = Harness::new(HarnessOpts {
            cols: 100,
            rows: 40,
            files: all,
            services,
            ..HarnessOpts::default()
        })
        .expect("the harness starts");
        set_option(&mut h, "prompt.layout", Value::Str(Arc::from("list")));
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

    fn bind(h: &mut Harness, key: &str, command: &str) {
        eval(h, &format!(r#"ned.keymap.set("global", "{key}", "{command}")"#));
    }

    fn texts(h: &Harness) -> Vec<String> {
        rows(h)
            .into_iter()
            .map(|row| row.split("  ").next().unwrap_or_default().to_owned())
            .collect()
    }

    /// The list renders `src/main.rs` as `main.rs  src/` before any annotation.
    fn paths(h: &Harness) -> Vec<String> {
        rows(h)
            .into_iter()
            .map(|row| {
                let mut parts = row.split("  ").map(str::trim).filter(|part| !part.is_empty());
                let name = parts.next().unwrap_or_default();
                match parts.next() {
                    Some(dir) if dir.ends_with('/') => format!("{dir}{name}"),
                    _ => name.to_owned(),
                }
            })
            .collect()
    }

    fn window(ed: &ned_core::Editor) -> ned_base::ViewId {
        ed.views
            .iter()
            .find(|(_, v)| v.role == ned_core::view::ViewRole::Window)
            .map(|(id, _)| id)
            .expect("a window")
    }

    fn current_buffer(h: &mut Harness) -> String {
        h.update(|cx| {
            let ed = cx.editor();
            let b = ed.views.get(window(ed)).expect("a view").buffer;
            ed.buffers.get(b).expect("a buffer").name().to_string()
        })
    }

    fn point(h: &mut Harness) -> (u32, u32) {
        h.update(|cx| {
            let ed = cx.editor();
            let v = ed.views.get(window(ed)).expect("a view");
            let text = ed.buffers.get(v.buffer).expect("a buffer").text();
            let (line, col) = text.to_line_col(v.sels.primary().head, ned_base::ColumnUnit::Char);
            (line + 1, col)
        })
    }

    #[test]
    fn a_pasted_project_location_keeps_the_literal_path_ahead_of_regex_matches() {
        let mut h = harness(&[("src/[id].rs", "one\ntwo"), ("src/i.rs", "wrong file")]);
        bind(&mut h, "<f5>", "file.find_project");
        h.keys("<f5>");
        let name = h.path("src/[id].rs");
        h.type_text(&format!("{}:2", name.display()));
        assert_eq!(paths(&h).first().map(String::as_str), Some("src/[id].rs"));
        h.keys("RET");
        assert_eq!(current_buffer(&mut h), "[id].rs");
        assert_eq!(point(&mut h), (2, 0));
    }

    #[test]
    fn file_finders_complete_the_name_while_a_location_is_typed() {
        let mut h = harness(&[("src/main.cpp", "one\ntwo\nthree\nfour")]);
        bind(&mut h, "<f5>", "file.find_project");
        h.keys("<f5>");
        h.type_text("main.cpp:");
        assert_eq!(paths(&h), ["src/main.cpp"]);
        h.type_text("2-");
        assert_eq!(paths(&h), ["src/main.cpp"]);
        h.keys("RET");
        assert_eq!(
            current_buffer(&mut h),
            "main.cpp",
            "an unfinished range opens the selected file"
        );
        assert_eq!(point(&mut h), (1, 0));
        h.keys("<f5>");
        let nested = h.path("src/main.cpp");
        h.type_text(&format!("{}:2-3", nested.display()));
        h.keys("RET");
        assert_eq!(current_buffer(&mut h), "main.cpp");
        assert_eq!(point(&mut h), (2, 0));
        h.update(|cx| {
            let ed = cx.editor();
            let sels = &ed.views[window(ed)].sels;
            assert!(sels.region.is_active());
            assert_eq!(sels.primary().range(), Some(4..14));
        });

        bind(&mut h, "<f6>", "file.find");
        h.keys("<f6>");
        h.type_text("mai:3:2");
        h.keys("TAB");
        assert!(prompt_input(&h).ends_with("main.cpp:3:2"));
        h.keys("RET");
        assert_eq!(point(&mut h), (3, 1));
        h.keys("<f6>");
        h.type_text("mai:7");
        h.keys("RET");
        assert_eq!(
            current_buffer(&mut h),
            "main.cpp",
            "a missing location leaves the window alone"
        );
        assert!(h.update(|cx| cx.editor().buffers.by_name("mai:7").is_none()));
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test creates and locks the journal fixture"
    )]
    fn recent_files_reports_failed_replay_and_reserves_input_during_retry() {
        use ned_base::{CpuPool, PoolConfig};
        use ned_platform::fs::ops::open_append;
        use ned_store::{Journal, JournalState, StoreConfig, StoreService};

        let services = ServiceOverrides {
            store: Some(Arc::new(|ctx| {
                StoreService::open(StoreConfig {
                    dir: ctx.dirs.state().to_path_buf(),
                    // Let the harness drive input while replay waits on another editor's lock.
                    cpu: CpuPool::new(PoolConfig::small()),
                    clock: Arc::clone(ctx.clock),
                    rt: ctx.rt.clone(),
                })
            })),
            ..Default::default()
        };
        let mut h = harness_with(&[("wanted.txt", "found"), ("other.txt", "other")], services);
        bind(&mut h, "<f5>", "file.recent");
        let path = h.isolation().dirs().state().join(RecentFiles::FILE);
        std::fs::create_dir_all(&path).expect("block the journal");
        h.keys("<f5>");
        let limit = Duration::from_secs(5);
        h.wait_for(|h| h.echo().is_some_and(|s| s.contains(RecentFiles::FILE)), limit)
            .expect("the I/O error names the journal");
        std::fs::remove_dir(&path).expect("unblock the journal");
        let journal = Journal::<RecentRecord>::open(path.clone()).expect("journal");
        for name in ["wanted.txt", "other.txt"] {
            journal
                .append(&RecentRecord::visit(&h.path(name), SystemTime::now()))
                .expect("visit");
        }
        let holder = open_append(&path, ned_store::atomic::STATE_FILE_MODE).expect("open the journal");
        ned_store::lock::lock_exclusive(&holder, &path).expect("another editor");
        h.keys("<f5>")
            .advance(Duration::from_millis(250))
            .type_text("wanted")
            .keys("RET");
        assert_eq!(h.buffer("scratch"), "");
        drop(holder);
        h.wait_for(
            |h| {
                h.core()
                    .read(|r| r.editor().buffers.by_name("wanted.txt").is_some())
                    .expect("editor")
            },
            limit,
        )
        .expect("the queued query picks the older visit");
        assert_eq!(current_buffer(&mut h), "wanted.txt");
        assert_eq!(h.buffer("scratch"), "");
    }

    #[test]
    fn a_literal_location_wins_only_if_it_is_a_picker_candidate() {
        if ned_platform::RUNNING_ON_WINDOWS {
            return;
        }
        let mut h = harness(&[("a.txt", "one\ntwo"), ("a.txt:2", "literal")]);
        let (base, literal) = (h.path("a.txt"), h.path("a.txt:2"));
        visited(&mut h, &[&base]);
        bind(&mut h, "<f5>", "file.recent");
        h.keys("<f5>");
        h.type_text("a.txt:2");
        h.keys("RET");
        assert_eq!(current_buffer(&mut h), "a.txt");
        assert_eq!(point(&mut h), (2, 0));
        visited(&mut h, &[&literal, &base]);
        h.keys("<f5>");
        h.type_text("a.txt:2");
        h.keys("RET");
        assert_eq!(current_buffer(&mut h), "a.txt:2");
        assert_eq!(point(&mut h), (1, 0));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test thread checks that the fixture directory really is unreadable"
    )]
    fn project_pickers_keep_readable_files_when_a_subfolder_is_locked() {
        use ned_platform::test_tools::{mode, set_mode};

        let mut h = harness(&[("found.txt", ""), ("locked/found-too.txt", "")]);
        let locked = h.path("locked");
        let Some(original) = mode(&locked).expect("fixture permissions") else {
            return;
        };
        bind(&mut h, "<f5>", "project.find_file");
        bind(&mut h, "<f6>", "file.find_project");
        set_mode(&locked, 0).expect("lock the subfolder");
        if std::fs::read_dir(&locked).is_ok() {
            set_mode(&locked, original).expect("restore permissions");
            return;
        }
        h.keys("<f5>");
        h.type_text("found");
        let project = paths(&h);
        h.keys("C-g <f6>");
        h.type_text("fou");
        h.type_text("nd");
        let filtered = paths(&h);
        h.keys("C-g <f6>");
        h.type_text("found");
        let again = paths(&h);
        h.keys("C-g");
        set_mode(&locked, original).expect("restore permissions");
        assert_eq!(project, ["found.txt"]);
        assert_eq!(filtered, ["found.txt"]);
        assert_eq!(again, ["found.txt"], "the readable listing stays cached");
        // Let the watch invalidate the cached listing after the permission change.
        h.settle();
        h.keys("<f6>");
        h.type_text("found");
        let unlocked = paths(&h);
        assert_eq!(unlocked, ["found.txt", "locked/found-too.txt"]);
        h.keys("C-g <f6>");
        h.type_text("found");
        h.keys("RET");
        assert_eq!(current_buffer(&mut h), "found.txt");
    }

    #[test]
    fn refining_cached_files_keeps_path_only_hits_last_and_visits_the_new_first_row() {
        let mut h = harness(&[("ax/test", ""), ("b/testx", ""), ("test/x", "")]);
        bind(&mut h, "<f5>", "file.find_project");
        h.keys("<f5>").type_text("tes").type_text("t");
        assert_eq!(paths(&h), ["ax/test", "b/testx", "test/x"]);
        h.keys("C-SPC").type_text("x");
        assert_eq!(paths(&h), ["b/testx", "ax/test", "test/x"]);
        h.keys("RET");
        assert_eq!(current_buffer(&mut h), "testx");
    }

    fn fd_with_201_path_matches() -> (Harness, Vec<String>) {
        let names: Vec<String> = (0..201).map(|k| format!("deep/n{k:03}")).collect();
        let files: Vec<(&str, &str)> = names.iter().map(|path| (path.as_str(), "\n")).collect();
        let mut h = harness(&files);
        bind(&mut h, "<f5>", "file.find_project");
        h.keys("<f5>");
        h.type_text("deep").settle();
        assert!(h.screen().contains("/200+"), "{}", h.screen());
        (h, names)
    }

    #[test]
    fn freezing_and_thawing_a_complete_external_search_reuse_its_rows() {
        use ned_platform::test_tools::{posix_script_program, set_mode};

        let mut h = harness_with(
            &[
                ("fake-fd", "#!/bin/sh\necho run >> calls\nprintf 'x.txt\\0'\n"),
                ("x.txt", ""),
            ],
            ned_app::headless::ext::services("proc"),
        );
        let script = h.path("fake-fd");
        set_mode(&script, 0o755).expect("executable");
        let program = posix_script_program(&script, h.fixture().dir());
        h.core().services().env.set_program("fd", Some(program));
        eval(&mut h, r#"ned.opt.fd.flags = { "--changed-within", "1d" }"#);
        bind(&mut h, "<f5>", "file.find_project");
        for (keys, frozen) in [("<f5> x", false), ("C-SPC", true), ("C-SPC", false)] {
            h.keys(keys).settle();
            h.wait_for(
                |h| h.core().services().jobs.is_drained() && paths(h) == ["x.txt"],
                Duration::from_secs(5),
            )
            .expect("external result");
            assert_eq!(refine_state(&h).1.is_some(), frozen);
            assert_eq!(h.fixture().read("calls").as_deref(), Some("run\n"));
        }
    }

    #[test]
    fn refining_searches_beyond_the_first_200_path_matches() {
        let (mut h, _) = fd_with_201_path_matches();
        h.keys("C-SPC").type_text("n200").settle();
        assert_eq!(paths(&h), ["deep/n200"]);
    }

    #[test]
    fn exporting_a_capped_search_includes_the_remaining_paths() {
        for lua in [false, true] {
            let (mut h, names) = fd_with_201_path_matches();
            if lua {
                eval(&mut h, "ned.picker.export()");
            } else {
                eval(&mut h, r#"ned.keymap.set("prompt", "M-a", "prompt.export")"#);
                h.keys("M-a");
            }
            h.settle();
            let listing = h.buffer("dir: deep");
            let paths: Vec<_> = listing
                .split_whitespace()
                .filter(|s| s.starts_with("deep/n"))
                .collect();
            assert_eq!(paths, names, "the complete listing");
        }
    }

    fn refine_state(h: &Harness) -> (String, Option<String>) {
        h.core()
            .read(|r| {
                let ed = r.editor();
                let prompt = ned_core::prompt::buffer::innermost(ed, ed.focused_frame()?)?;
                let info = ned_complete::session::session(ed, prompt)?;
                Some((info.input.to_string(), info.frozen.map(|q| q.to_string())))
            })
            .expect("free")
            .expect("a session")
    }

    #[test]
    fn project_grep_keeps_the_column_of_an_omitted_line() {
        let text = format!("{}needle\n", "x".repeat(1200));
        let mut h = harness(&[("long.txt", &text)]);
        bind(&mut h, "<f5>", "grep.project");
        h.keys("<f5>").type_text("needle");
        h.advance(ned_complete::session::ASYNC_DEBOUNCE);
        h.keys("RET");
        assert_eq!(point(&mut h), (1, 1200));
    }

    #[test]
    fn project_grep_jumps_to_the_match_in_the_unsaved_text() {
        let mut h = harness(&[("notes.txt", "first\na needle\n")]);
        bind(&mut h, "<f5>", "grep.project");
        h.keys("C-x C-f notes.txt RET").settle();
        h.type_text("inserted\n");
        h.keys("<f5>").type_text("needle");
        h.advance(ned_complete::session::ASYNC_DEBOUNCE);
        h.keys("RET");
        assert_eq!(point(&mut h), (3, 2));
    }

    #[test]
    fn grep_here_finds_unsaved_lines_through_a_link_to_the_parent() {
        let mut h = harness(&[("real/sub/a.rs", "first\na needle\n"), ("real/sub/b.rs", "")]);
        if !ned_platform::test_tools::symlink_or_skip("real", h.path("link")) {
            return;
        }
        bind(&mut h, "<f5>", "grep.here");
        h.keys("C-x C-f real/sub/a.rs RET").settle();
        h.type_text("inserted\n");
        h.keys("C-x C-f").type_text("../../link/sub/b.rs");
        h.keys("RET").settle();
        assert!(h.update(|cx| {
            let ed = cx.editor();
            ned_core::view::buffer_dir(ed, window(ed)).ends_with("link/sub")
        }));
        h.keys("<f5>").type_text("needle");
        h.advance(ned_complete::session::ASYNC_DEBOUNCE);
        h.keys("RET");
        assert_eq!(current_buffer(&mut h), "a.rs");
        assert_eq!(point(&mut h), (3, 2));
    }

    #[test]
    fn abort_keeps_the_last_keys_in_search_history() {
        let mut h = harness(&[]);
        bind(&mut h, "<f5>", "grep.project");
        h.keys("<f5>").keys("a b c C-g");
        h.keys("<f5> M-p");
        assert_eq!(prompt_input(&h), "abc");
    }

    #[test]
    fn identical_history_labels_keep_literal_and_refined_queries_separate() {
        let mut h = harness(&[("a.c", "alpha › beta\n")]);
        bind(&mut h, "<f5>", "grep.project");
        eval(
            &mut h,
            r#"ned.keymap.set("prompt", "C-r", "prompt.history_pick")"#,
        );
        h.keys("<f5>");
        h.type_text("alpha");
        h.keys("C-SPC");
        h.type_text("beta");
        h.keys("RET");
        h.keys("<f5>");
        h.type_text("alpha › beta");
        h.advance(ned_complete::session::ASYNC_DEBOUNCE);
        h.keys("RET");
        h.keys("<f5> C-r");
        assert_eq!(texts(&h), ["alpha › beta", "alpha › beta"]);
        h.keys("RET");
        assert_eq!(refine_state(&h), ("alpha › beta".to_owned(), None));
        h.keys("C-g");
    }

    fn window_at(h: &Harness) -> (String, u32) {
        h.core()
            .read(|r| {
                let ed = r.editor();
                let v = ed.views.get(window(ed)).expect("a view");
                let b = ed.buffers.get(v.buffer).expect("a buffer");
                let (line, _) = b
                    .text()
                    .to_line_col(v.sels.primary().head, ned_base::ColumnUnit::Char);
                (b.name().to_string(), line + 1)
            })
            .expect("the editor is free")
    }

    #[test]
    fn an_aborted_preview_leaves_the_windows_own_point_to_a_walk_back() {
        for layout in ["float", "list", "inline"] {
            let mut h = harness(&[]);
            set_option(&mut h, "prompt.layout", Value::from(layout));
            let root = h.path("");
            let text: String = (1..=50).map(|n| format!("line {n}\n")).collect();
            let far = buffer_in(&mut h, "far", &root, &text);
            let near = buffer_in(&mut h, "near", &root, "near\n");
            let view = h.update(move |cx| {
                let view = window(cx.editor());
                let other = ops::split(cx, view, Axis::Vertical, true, None).expect("a split");
                let ed = cx.editor();
                for (view, line) in [(view, 10), (other, 20)] {
                    ops::show(ed, view, far).expect("far");
                    let at = ed
                        .buffers
                        .get(far)
                        .expect("alive")
                        .text()
                        .line_range(line - 1)
                        .start;
                    ed.views[view].sels = SelectionSet::new(at);
                    ops::show(ed, view, near).expect("near");
                }
                ops::select(ed, view).expect("the first window");
                view
            });
            bind(&mut h, "<f5>", "buffer.switch");
            h.keys("<f5>");
            h.type_text("far");
            h.keys("M-P");
            h.advance(ned_complete::preview::DELAY);
            h.settle();
            let shown = h.update(move |cx| cx.editor().views.iter().any(|(_, v)| v.buffer == far));
            assert!(shown, "{layout}: a preview:\n{}", h.screen());
            h.keys("C-g");
            h.settle();
            assert_eq!(window_at(&h).0, "near", "{layout}: given back");
            h.update(move |cx| ned_core::view::history::back(cx.editor(), view).expect("far"));
            assert_eq!(window_at(&h), ("far".to_owned(), 10), "{layout}");
        }
    }

    fn visited(h: &mut Harness, paths: &[&Path]) {
        let paths: Vec<std::path::PathBuf> = paths.iter().map(|p| p.to_path_buf()).collect();
        h.update(move |cx| {
            let recent = cx.services().store.journal::<RecentFiles>();
            let start = SystemTime::now() - Duration::from_secs(100);
            for (i, path) in paths.iter().enumerate() {
                recent.append(RecentRecord::visit(path, start + Duration::from_secs(i as u64)));
            }
        });
    }

    #[test]
    fn a_file_keeps_its_place_when_two_sessions_together_exceed_the_limit() {
        use ned_store::DocSchema;
        use ned_store::schema::places::{DOCUMENT, PLACES_LIMIT, Places};
        let mut h = harness(&[("b.txt", "one\ntwo\n")]);
        let mut mine = Places::default();
        let mut theirs = Places::default();
        let time = |s| std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        // A place is kept under the path as ned shows it (`/` on Windows too).
        let path = |name: &str| ned_platform::path::into_shown(h.path(name));
        for i in 0..PLACES_LIMIT - 1 {
            mine.set(&path(&format!("f{i}")), (0, 0), time(3));
        }
        for (name, t) in [("a.txt", 2), ("b.txt", 2), ("z.txt", 1)] {
            theirs.set(&path(name), (1, 0), time(t));
        }
        h.update(move |cx| {
            cx.services().store.document::<Places>(DOCUMENT).update(|p| {
                *p = Places::merge(mine, theirs);
            })
        });
        set_option(&mut h, "files.restore_cursor", Value::Bool(true));
        h.keys("C-x C-f b.txt RET").settle();
        assert_eq!(point(&mut h), (2, 0));
    }

    fn buffer_in(h: &mut Harness, name: &str, dir: &Path, text: &str) -> BufferId {
        let (name, dir, text) = (name.to_owned(), dir.to_path_buf(), text.to_owned());
        h.update(move |cx| {
            let listed = BufferProps {
                visibility: Some(Visibility::Listed),
                ..BufferProps::of(BufferKind::Scratch)
            };
            let spec = BufferSpec::new(&name, BufferKind::Scratch)
                .with_props(listed)
                .in_dir(dir)
                .with_text(Text::from(text.as_str()));
            cx.editor().create_buffer(spec)
        })
    }

    #[test]
    fn switching_buffers_stops_the_paste_preview_without_rotating_the_ring() {
        let mut h = harness(&[]);
        bind(&mut h, "<f5>", "edit.yank_pop");
        eval(
            &mut h,
            r#"ned.kill.new("older\nentry") ned.kill.new("first\nentry")"#,
        );
        let root = h.path("");
        let other = buffer_in(&mut h, "other", &root, "tail");
        h.keys("<f5>");
        let original = h.update(|cx| {
            let ed = cx.editor();
            let view = window(ed);
            let original = ed.views[view].buffer;
            assert!(!ed.buffers.get(original).expect("scratch").decor().is_empty());
            ops::show(ed, view, other).expect("switch buffer");
            original
        });
        h.keys("<down>");
        h.update(|cx| {
            let ed = cx.editor();
            assert!(!ed.prompts.is_empty());
            for b in [original, other] {
                assert!(ed.buffers.get(b).expect("buffer").decor().is_empty());
            }
        });
        h.keys("RET");
        assert!(h.update(|cx| cx.editor().prompts.is_empty()));
        assert_eq!(h.buffer("scratch"), "");
        assert_eq!(h.buffer("other"), "tail");
        assert_eq!(
            eval(&mut h, "return (ned.kill.get())"),
            Value::from("first\nentry")
        );
    }

    #[test]
    fn a_rectangle_picked_from_the_ring_cannot_be_cycled() {
        let mut h = harness(&[]);
        bind(&mut h, "<f5>", "edit.yank_pop");
        eval(
            &mut h,
            r#"ned.buffer.current():insert(0, "abc\ndef")
               ned.view.current():set_selections { 1 }
               ned.kill.new("Q")
               ned.kill.new({"1", "2"}, {rect = true})"#,
        );
        h.keys("<f5>");
        let shown = h.screen();
        assert!(shown.contains("a1bc") && shown.contains("d2ef"), "{shown}");
        assert_eq!(h.buffer("scratch"), "abc\ndef");
        h.keys("RET");
        assert_eq!(h.buffer("scratch"), "a1bc\nd2ef");
        h.keys("<f5>");
        assert_eq!(h.buffer("scratch"), "a1bc\nd2ef");
    }

    #[test]
    fn an_edit_inside_a_paste_reopens_the_picker() {
        let mut h = harness(&[]);
        bind(&mut h, "<f5>", "edit.yank_pop");
        bind(&mut h, "<f6>", "clipboard.paste");
        eval(
            &mut h,
            r#"ned.buffer.current():insert(0, "a-b")
               ned.view.current():set_selections({{mark = 1, head = 2}}, {region = "active"})
               ned.kill.new("Q")
               ned.kill.new("XX")
               ned.kill.new("first")"#,
        );
        h.keys("<f6>");
        assert_eq!(h.buffer("scratch"), "afirstb");
        h.keys("<f5>");
        assert_eq!(h.buffer("scratch"), "aXXb");
        eval(&mut h, r#"ned.buffer.current():insert(2, "Z")"#);
        h.keys("<f5>");
        assert_eq!(h.buffer("scratch"), "aXZXb");
        assert!(h.update(|cx| !cx.editor().prompts.is_empty()));
        h.keys("C-g");
    }

    fn rust_buffers(h: &mut Harness) {
        let root = h.path("");
        let a = buffer_in(h, "a.rs", &root, "fn alpha() {}\nstruct Beta;\n");
        let b = buffer_in(h, "b.rs", &root, "mod outer {\n    fn gamma() {}\n}\n");
        buffer_in(h, "c.txt", &root, "fn not_rust() {}\n");
        h.update(move |cx| {
            let rust = cx.editor().reg.modes.id("rust").expect("the rust mode");
            for id in [a, b] {
                ned_core::mode::activate::set_major(cx, id, rust).expect("rust");
            }
            let ed = cx.editor();
            let view = ed
                .focused_frame()
                .and_then(|f| ed.focused_view(f))
                .expect("a window");
            ed.show_buffer(view, a);
        });
    }

    #[test]
    fn visited_files_replace_disk_hits_before_the_reference_limit() {
        use ned_complete::symbol_index::{MAX_USES, UseFiles, WholeSymbol, symbol_uses};

        let disk = "target\n".repeat(MAX_USES + 1);
        let mut h = harness(&[("a.txt", &disk), ("z.txt", "target\n")]);
        h.keys("C-x C-f a.txt RET").settle();
        let root = h.path("");
        let path = h.path("a.txt");
        let files = h.update(|cx| {
            let buffer = cx.editor().buffers.visiting(&path).expect("open file");
            cx.edit(buffer)
                .expect("writable")
                .replace(0..disk.len(), "other\ntarget();\n")
                .expect("edit");
            let files = UseFiles::snapshot(cx.editor(), vec![root]);
            cx.edit(buffer)
                .expect("writable")
                .insert(0, "later\n")
                .expect("later edit");
            Arc::new(files)
        });
        let uses = h
            .run("test.symbol_uses", move |core| async move {
                let symbol = WholeSymbol::new("target", "_")?;
                symbol_uses(&core, &files, &symbol, &ned_base::CancelToken::never()).await
            })
            .expect("search finishes")
            .expect("results");
        assert!(!uses.capped);
        assert_eq!(uses.hits.len(), 2);
        assert_eq!(uses.hits[0].path.as_ref(), path.as_path());
        assert_eq!(uses.hits[0].line_number, 2);
        assert_eq!(uses.hits[0].line, b"target();");
        assert_eq!(uses.hits[1].path.as_ref(), h.path("z.txt").as_path());
    }

    #[test]
    fn symbol_uses_keeps_readable_hits_when_another_root_is_gone() {
        use ned_complete::symbol_index::{UseFiles, WholeSymbol, symbol_uses};

        let text = format!("fn caller() {{ target(); }}\n{} target();\n", "界".repeat(600));
        let mut h = harness(&[("use.rs", &text)]);
        let file = h.path("use.rs");
        let roots = vec![h.path("missing"), file.clone()];
        let files = h.update(|cx| Arc::new(UseFiles::snapshot(cx.editor(), roots)));
        let uses = h
            .run("test.symbol_uses", move |core| async move {
                let symbol = WholeSymbol::new("target", "_")?;
                symbol_uses(&core, &files, &symbol, &ned_base::CancelToken::never()).await
            })
            .expect("the search finishes")
            .expect("partial results");
        assert_eq!(uses.hits.len(), 2);
        assert!(
            uses.incomplete
                .as_deref()
                .is_some_and(|note| note.contains("missing"))
        );
        let long = &uses.hits[1];
        let excerpt = std::str::from_utf8(&long.line).expect("a whole character at each end");
        assert_eq!(long.offset + excerpt.find("target").expect("the match"), 1801);
        assert!(long.line.len() <= 1006);
        assert_eq!(uses.hits[0].path.as_ref(), file.as_path());
        assert_eq!(uses.hits[0].line_number, 1);
        assert!(h.update(|cx| {
            cx.editor()
                .messages
                .lines()
                .any(|line| line.contains("Search incomplete: 1 skipped") && line.contains("missing"))
        }));
    }

    fn index_lib(h: &mut Harness, pos: usize) {
        use ned_complete::symbol_index::{Stamp, Symbol, SymbolAt, SymbolIndex, SymbolSource};

        let path: Arc<Path> = Arc::from(h.path("old/lib.rs"));
        let file = Arc::clone(&path);
        let stamp = h
            .run("stat", move |core| async move {
                Stamp::of(&core.services().vfs.stat(&file).await.expect("lib.rs"))
            })
            .expect("file metadata");
        h.update(|cx| {
            let ed = cx.editor();
            let rust = ed.reg.modes.id("rust").expect("rust");
            let lang = ned_core::syntax::languages::mode_language(ed, rust).expect("language");
            let symbol = Symbol {
                name: Arc::from("delta"),
                kind: Arc::from("function"),
                container: Arc::from([]),
                at: SymbolAt::File {
                    path: Arc::clone(&path),
                    pos,
                },
                source: SymbolSource::Indexed,
            };
            let symbols: Arc<[Symbol]> = Arc::from([symbol]);
            SymbolIndex::of(ed).replace_files(None, [], [(path, Some(stamp), lang, symbols)]);
        });
    }

    #[test]
    fn a_large_visit_hides_disk_rows_and_refreshes_on_demand() {
        use ned_complete::symbol_index::{SymbolAt, SymbolIndex, refresh_lookup};

        let source = format!("fn delta() {{}}\n// {}\n", " ".repeat(1 << 20));
        let mut h = harness(&[("old/lib.rs", &source)]);
        index_lib(&mut h, 3);
        h.keys("C-x C-f old/lib.rs RET").settle();
        let path = h.path("old/lib.rs");
        let (buffer, index) = h.update(|cx| {
            let ed = cx.editor();
            let buffer = ed.buffers.visiting(&path).expect("lib.rs");
            let index = SymbolIndex::of(ed);
            let (language, _) = index.file(&path, None).expect("indexed");
            assert!(index.buffer(buffer).is_none());
            assert!(index.files_matching(language, |_| true).is_empty());
            cx.edit(buffer)
                .expect("writable")
                .insert(0, "\n\n")
                .expect("edit");
            (buffer, index)
        });
        let lookup = |h: &mut Harness| {
            h.run("lookup", move |core| async move {
                refresh_lookup(&core, buffer, [buffer], false).await
            })
            .expect("lookup finishes")
            .expect("refreshed");
        };
        lookup(&mut h);
        let found = index.definitions("delta");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].at, SymbolAt::Buffer { buffer, pos: 5 });
        set_option(&mut h, "syntax.whole_tree_max_bytes", Value::Int(0));
        h.update(|cx| cx.edit(buffer).expect("writable").insert(0, "\n").expect("edit"));
        lookup(&mut h);
        assert!(index.definitions("delta").is_empty());
    }

    #[test]
    fn a_clean_visit_without_a_tree_keeps_one_verified_disk_outline() {
        use ned_complete::symbol_index::{SymbolAt, SymbolIndex, refresh_lookup};

        let mut h = harness(&[("old/lib.rs", "fn delta() {}\n")]);
        set_option(&mut h, "syntax.whole_tree_max_bytes", Value::Int(0));
        index_lib(&mut h, 3);
        h.keys("C-x C-f old/lib.rs RET").settle();
        let path = h.path("old/lib.rs");
        let (buffer, index) = h.update(|cx| {
            let ed = cx.editor();
            (ed.buffers.visiting(&path).expect("lib.rs"), SymbolIndex::of(ed))
        });
        assert!(index.buffer(buffer).is_none());
        let found = index.definitions("delta");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].at, SymbolAt::Buffer { buffer, pos: 3 });
        bind(&mut h, "<f5>", "symbol.pick_project");
        h.keys("<f5>").type_text("delta");
        assert_eq!(rows(&h).iter().filter(|row| row.contains("delta")).count(), 1);
        h.keys("C-g");
        h.update(|cx| cx.edit(buffer).expect("writable").insert(0, "\n").expect("edit"));
        h.run("lookup", move |core| async move {
            refresh_lookup(&core, buffer, [buffer], false).await
        })
        .expect("lookup finishes")
        .expect("refreshed");
        assert!(index.definitions("delta").is_empty());
    }

    #[test]
    fn imenu_follows_a_replaced_file_outline_even_when_the_old_offset_still_names_the_symbol() {
        let mut h = harness(&[("old/lib.rs", "fn delta() {}\n")]);
        rust_buffers(&mut h);
        index_lib(&mut h, 3);
        bind(&mut h, "<f5>", "symbol.pick_project");
        h.keys("<f5>").type_text("delta");
        let prefix = "// delta\n\n";
        h.fixture()
            .write("old/lib.rs", &format!("{prefix}fn delta() {{}}\n"))
            .expect("external edit");
        index_lib(&mut h, prefix.len() + 3);
        h.keys("RET");
        assert_eq!(current_buffer(&mut h), "lib.rs");
        assert_eq!(point(&mut h), (3, 3));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test thread removes and checks its fixture directory"
    )]
    fn imenu_does_not_recreate_a_removed_directory() {
        let mut h = harness(&[("old/lib.rs", "fn delta() {}\n")]);
        rust_buffers(&mut h);
        index_lib(&mut h, 3);
        bind(&mut h, "<f5>", "symbol.pick_project");
        h.keys("<f5>").type_text("delta");
        assert!(rows(&h).iter().any(|row| row.contains("delta")));
        std::fs::remove_dir_all(h.path("old")).expect("branch removed old");
        h.keys("RET");
        assert!(!h.path("old").exists());
        assert_eq!(current_buffer(&mut h), "a.rs");
        let path = h.path("old/lib.rs");
        assert!(h.update(|cx| cx.editor().buffers.visiting(&path).is_none()));
    }

    /// Bookmark lines start at zero, while `point` reports lines from one.
    fn bookmark(name: &str, path: &Path, line: u32, col: u32) -> Bookmark {
        Bookmark {
            name: name.into(),
            kind: "file".into(),
            path: path.to_path_buf(),
            pos: Some(BookmarkPos { line, col, byte: 0 }),
            front: String::new(),
            rear: String::new(),
            created: 0,
            modified: 0,
            slot: None,
            stored: false,
        }
    }

    #[test]
    fn a_slot_jumps_to_the_same_file_after_a_same_second_merge_in_either_order() {
        use ned_store::DocSchema;
        for reverse in [false, true] {
            let mut h = harness(&[("a/mod.rs", "first\n"), ("b/mod.rs", "second\n")]);
            let pin = |path: &str| {
                let mut marks = Bookmarks::default();
                marks.set(Bookmark {
                    slot: Some("a".into()),
                    stored: true,
                    ..bookmark("mod.rs", &h.path(path), 0, 0)
                });
                marks
            };
            let (a, b) = (pin("a/mod.rs"), pin("b/mod.rs"));
            h.update(move |cx| {
                cx.services()
                    .store
                    .document::<Bookmarks>("bookmarks")
                    .update(|bookmarks| {
                        *bookmarks = if reverse {
                            Bookmarks::merge(b, a)
                        } else {
                            Bookmarks::merge(a, b)
                        };
                    })
            });
            bind(&mut h, "<f5>", "pin.jump");
            h.keys("<f5> a");
            assert_eq!(h.buffer("mod.rs"), "second\n");
        }
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test writes the state file before the editor starts and reads it after a save"
    )]
    fn saved_pins_keep_their_slots_after_startup_and_another_store() {
        let state = Arc::new(std::sync::Mutex::new(None::<std::path::PathBuf>));
        let seen = Arc::clone(&state);
        let store: ned_app::assemble::ServiceFactory<ned_store::StoreService> = Arc::new(move |ctx| {
            let dir = ctx.dirs.state().to_path_buf();
            std::fs::create_dir_all(dir.join("pinned")).expect("the state directory");
            let file = dir.join("pinned/a.txt");
            std::fs::write(&file, "one\ntwo\nthree\n").expect("the pinned file");
            let pins = serde_json::json!({
                "format": "ned.bookmarks", "version": 2, "rev": 1,
                "bookmarks": [
                    { "name": "a.txt", "kind": "file", "path": file, "slot": "a", "stored": true,
                      "pos": { "line": 1, "col": 0, "byte": 4 }, "front": "two\nthree\n", "rear": "one\n",
                      "created": 1, "modified": 1 },
                    { "name": "plan", "kind": "file", "path": file, "slot": "C-x",
                      "pos": { "line": 2, "col": 0, "byte": 8 }, "front": "three\n", "rear": "one\ntwo\n",
                      "created": 1, "modified": 1 }
                ]
            });
            std::fs::write(dir.join("bookmarks.json"), pins.to_string()).expect("the pins file");
            *seen.lock().expect("free") = Some(dir.clone());
            ned_store::StoreService::open(ned_store::StoreConfig {
                dir,
                cpu: ctx.cpu.clone(),
                clock: Arc::clone(ctx.clock),
                rt: ctx.rt.clone(),
            })
        });
        let mut h = harness_with(
            &[],
            ned_app::assemble::ServiceOverrides {
                store: Some(store),
                ..Default::default()
            },
        );
        let dir = state.lock().expect("free").clone().expect("the store was made");
        h.update(|cx| cx.emit(ned_core::event::kinds::EventKind::StartupIdle, None, Vec::new()));
        h.run("test.load", |core| async move {
            core.services().store.load_all().await;
        });
        bind(&mut h, "<f5>", "pin.jump");
        bind(&mut h, "<f7>", "pin.store");
        h.keys("<f5> a");
        assert_eq!(current_buffer(&mut h), "a.txt", "the saved slot jumps");
        assert_eq!(point(&mut h), (2, 0));
        h.keys("<f5> C-x");
        assert_eq!(point(&mut h), (3, 0), "a modified key's slot too");
        h.keys("<f7> z");
        h.run("test.flush", |core| async move {
            core.services().store.flush(Duration::from_secs(2)).await;
        });
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("bookmarks.json")).expect("saved"))
                .expect("JSON");
        assert_eq!(written["version"], 2);
        let names: Vec<(&str, &str)> = written["bookmarks"]
            .as_array()
            .expect("bookmarks")
            .iter()
            .map(|b| (b["name"].as_str().unwrap_or(""), b["slot"].as_str().unwrap_or("")))
            .collect();
        assert_eq!(names, [("a.txt", "a"), ("plan", "C-x"), ("a.txt<2>", "z")]);
    }

    #[test]
    fn narrow_delete_bound_in_the_prompt_map_deletes_without_running_itself() {
        let mut h = harness(&[]);
        bind(&mut h, "<f5>", "buffer.switch");
        eval(
            &mut h,
            r#"ned.keymap.set("prompt", "<backspace>", "prompt.narrow_delete")"#,
        );
        h.keys("<f5> a l <backspace>");
        assert_eq!(prompt_input(&h), "a");
        h.keys("C-g");
    }

    #[test]
    fn an_imenu_item_of_a_buffer_killed_meanwhile_is_refused() {
        let mut h = harness(&[]);
        rust_buffers(&mut h);
        bind(&mut h, "<f5>", "symbol.pick_project");
        h.keys("<f5>");
        h.type_text("gamma");
        h.update(|cx| {
            let ed = cx.editor();
            let b = ed.buffers.by_name("b.rs").expect("b.rs");
            ed.kill_buffer(b);
        });
        h.keys("RET");
        assert_eq!(current_buffer(&mut h), "a.rs", "the window keeps a live buffer");
    }
}
