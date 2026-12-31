// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread prepares files and waits for the editor"
)]

mod common;

use common::{buffer_id, harness, harness_with};
use futures_util::FutureExt;
use ned_app::headless::Harness;
use ned_base::InputSeq;
use ned_core::modal;
use ned_core::value::Value;
use ned_display::{ImeRequest, InputEvent, Mods, TextSource, UiMsg, UnderlineKind, ViewContent};

fn ime(h: &Harness) -> ImeRequest {
    h.snapshot()
        .frames
        .first()
        .map(|frame| frame.ime)
        .expect("a frame")
}

fn enter(h: &mut Harness, name: &str) {
    let scratch = buffer_id(h, "scratch");
    h.update(|cx| {
        let state = cx.editor().reg.states.id(name).expect("a built-in state");
        modal::enter(cx, scratch, state).expect("the state is entered");
    });
    h.settle();
}

#[test]
fn a_normal_state_search_takes_ime_text_only_while_searching() {
    let mut h = harness();
    h.type_text("東京").keys("C-a");
    enter(&mut h, "normal");
    assert!(!ime(&h).allowed);
    h.keys("C-s");
    assert!(ime(&h).allowed);
    h.send(UiMsg::Input(InputEvent::Preedit {
        seq: InputSeq::default(),
        text: "とうきょう".into(),
        cursor: None,
    }));
    h.send(UiMsg::Input(InputEvent::Text {
        seq: InputSeq::default(),
        text: Box::from("東京"),
        source: TextSource::Ime,
    }));
    assert_eq!(selected_file(&mut h, "scratch").head, "東京".len());
    assert_eq!(h.buffer("scratch"), "東京");
    h.send(UiMsg::Input(InputEvent::Preedit {
        seq: InputSeq::default(),
        text: "x".into(),
        cursor: None,
    }));
    h.keys("M-e RET");
    assert!(ime(&h).allowed, "the search resumed");
    let count = |h: &Harness| {
        h.core()
            .read(|r| ned_core::command::lossage::recent(r.editor()).len())
            .expect("the editor is free")
    };
    let before = count(&h);
    h.send(UiMsg::Input(InputEvent::Text {
        seq: InputSeq::default(),
        text: "x".into(),
        source: TextSource::Ime,
    }));
    assert_eq!(
        count(&h),
        before,
        "the old commit cannot extend the resumed search"
    );
    h.interrupt();
    assert!(!ime(&h).allowed);
}

#[test]
fn a_composition_shows_at_point_until_the_commit_replaces_it() {
    let mut h = harness();
    enter(&mut h, "insert");
    h.type_text("ab");
    h.send(UiMsg::Input(InputEvent::Preedit {
        seq: InputSeq::default(),
        text: Box::from("かな"),
        cursor: Some((6, 6)),
    }));
    assert!(h.screen().contains("abかな"), "inline at point: {}", h.screen());
    assert_eq!(h.buffer("scratch"), "ab", "a composition is no text yet");
    // This models conversion with the space bar. The cursor range highlights the one converted segment.
    h.send(UiMsg::Input(InputEvent::Preedit {
        seq: InputSeq::default(),
        text: Box::from("仮名"),
        cursor: Some((0, 6)),
    }));
    let underline = |text: &str| {
        let snap = h.snapshot();
        let frame = snap.frames.first().expect("a frame");
        let view = frame.views.iter().find(|v| v.selected).expect("the window");
        let ViewContent::Text(view) = &view.content else {
            panic!("a text view")
        };
        let row = view.rows.iter().find(|r| r.text.contains(text)).expect("the row");
        let at = u32::try_from(row.text.find(text).expect("shown")).expect("a short row");
        let run = row
            .runs
            .iter()
            .find(|r| r.text.0 == at)
            .expect("a run of its own");
        snap.styles.get(run.style).underline.map(|(kind, _)| kind)
    };
    assert!(
        h.screen().contains("ab仮名"),
        "converted in place: {}",
        h.screen()
    );
    assert_eq!(underline("仮名"), Some(UnderlineKind::Double), "the segment");
    let underline_of = |style| h.snapshot().styles.get(style).underline.map(|(kind, _)| kind);
    let request = ime(&h);
    assert_eq!(
        (underline_of(request.style), underline_of(request.segment)),
        (Some(UnderlineKind::Line), Some(UnderlineKind::Double)),
        "a terminal's composition, which the UI draws, is underlined, its segment twice"
    );
    h.send(UiMsg::Input(InputEvent::Text {
        seq: InputSeq::default(),
        text: Box::from("仮名"),
        source: TextSource::Ime,
    }));
    assert_eq!(h.buffer("scratch"), "ab仮名", "the commit inserts its text");
    let view = h.snapshot().frames[0]
        .views
        .iter()
        .find(|v| v.selected)
        .expect("window");
    let ViewContent::Text(text) = &view.content else {
        panic!("text")
    };
    assert_eq!(text.rows[0].text.trim_end(), "ab仮名", "one copy after commit");
    assert!(
        text.rows[0]
            .runs
            .iter()
            .all(|run| h.snapshot().styles.get(run.style).underline.is_none())
    );
}

fn lua(h: &mut Harness, source: &str) -> Value {
    common::eval_lua(h, "integration.lua", source.to_owned()).unwrap_or_else(|err| panic!("{err}"))
}

#[test]
fn typing_during_a_grammar_lookup_postpones_the_question() {
    use std::time::Duration;

    use ned_app::headless::{HarnessOpts, ext};
    use ned_base::{CancelToken, PoolConfig, Prio};
    use ned_core::{option::OptScope, runtime::feed::InputFeed};

    let mut h = Harness::new(HarnessOpts {
        services: ext::proc::services(),
        cpu: Some(PoolConfig {
            io_workers: 1,
            ..PoolConfig::small()
        }),
        files: vec![("slow.clj".into(), "(a)".into())],
        ..Default::default()
    })
    .expect("editor");
    lua(
        &mut h,
        r#"
        ned.opt.language.grammar_sources = { clojure = { git = "file:///local/grammars" } }
        ned.opt.git.program = "missing-git-for-test"
    "#,
    );
    h.keys("C-x C-f slow.clj RET")
        .settle()
        .advance(Duration::from_secs(1));
    assert!(h.update(|cx| cx.editor().prompts.is_empty()));

    // Repair Git with the only I/O worker occupied. Type before the visit can
    // finish checking the cache, even on a machine with an instant disk.
    h.run("type during grammar lookup", |core| async move {
        let (option, input) = core
            .read(|r| {
                let ed = r.editor();
                (
                    ed.reg.options.id("git.program").expect("Git option"),
                    ed.ext.get::<InputFeed>().expect("input lane").clone(),
                )
            })
            .expect("editor");
        let cpu = &core.services().cpu;
        let (resume, hold) = std::sync::mpsc::channel::<()>();
        let worker = cpu.run(Prio::Io, CancelToken::never(), move |_| {
            let _ = hold.recv();
        });
        let typing = async {
            core.set_option(option, OptScope::Global, Value::from("git"))
                .await
                .expect("set Git");
            while cpu.in_flight() == 1 {
                tokio::task::yield_now().await;
            }
            let generation = || core.read(|r| r.editor().input_generation()).expect("editor");
            let before = generation();
            input.keys("n").expect("type into the file");
            while generation() == before {
                tokio::task::yield_now().await;
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(5), typing).await;
        drop(resume);
        worker.await.expect("worker released");
        result.expect("the visit resumed and the key reached the editor");
    })
    .expect("lookup finished");
    assert_eq!(h.buffer("slow.clj"), "n(a)");
    h.advance(Duration::from_millis(400));
    assert!(h.update(|cx| cx.editor().prompts.is_empty()));
    h.keys("x").settle();
    assert_eq!(h.buffer("slow.clj"), "nx(a)");
    assert!(
        h.screen().contains("Install the Clojure grammar"),
        "{}",
        h.screen()
    );
    h.send(UiMsg::Input(InputEvent::Text {
        seq: InputSeq::default(),
        text: Box::from("仮名"),
        source: TextSource::Ime,
    }));
    assert_eq!(h.buffer("slow.clj"), "nx仮名(a)");
    assert!(h.update(|cx| cx.editor().prompts.is_empty()));
}

#[test]
fn grammar_refusals_survive_a_restart_and_follow_the_language() {
    use std::sync::Arc;
    use std::time::Duration;

    use ned_app::headless::{HarnessOpts, ext, isolation::Isolation};
    use ned_core::{server, session::record, view::frame::WindowSink};
    use ned_store::{StoreConfig, StoreService};

    let shared = Isolation::new().expect("private state");
    let dir = shared.dirs().state().to_owned();
    let mut services = ext::proc::services();
    services.store = Some(Arc::new(move |ctx| {
        StoreService::open(StoreConfig {
            dir: dir.clone(),
            cpu: ctx.cpu.clone(),
            clock: Arc::clone(ctx.clock),
            rt: ctx.rt.clone(),
        })
    }));
    let start = || {
        let mut h = Harness::new(HarnessOpts {
            services: services.clone(),
            files: vec![("a.clj".into(), "(a)".into()), ("b.bat".into(), "echo b".into())],
            ..Default::default()
        })
        .expect("editor");
        lua(
            &mut h,
            r#"
            local source = { git = "file:///local/grammars", rev = "HEAD" }
            ned.opt.language.grammar_sources = { clojure = source, batch = source }
        "#,
        );
        h
    };
    let no_fetch = |h: &mut Harness| {
        if h.update(|cx| cx.editor().buffers.by_name("Messages").is_some()) {
            assert!(!h.buffer("Messages").contains("Fetching and building"));
        }
    };
    let mut h = start();
    let restoring = h.update(record::pause_now);
    h.keys("C-x C-f a.clj RET").settle();
    h.keys("C-x C-f b.bat RET").settle();
    assert!(h.update(|cx| cx.editor().prompts.is_empty()));
    let frame = h.update(|cx| {
        let frame = server::current(cx.editor()).expect("the window");
        assert!(server::park(cx, frame));
        frame
    });
    drop(restoring);
    lua(&mut h, "ned.opt.language.auto_install = true");
    h.settle();
    assert!(h.update(|cx| cx.editor().prompts.is_empty()));
    no_fetch(&mut h);

    // A native frontend can refuse to open the parked frame after it is attached.
    h.update(|cx| {
        cx.editor().ext.insert(WindowSink(Arc::new(|_| {})));
    });
    let reopen = |h: &mut Harness| {
        h.update(|cx| {
            assert_eq!(
                server::open_frame(cx, server::Frontend::Gui, None).expect("reopen"),
                frame
            );
            cx.editor().frames.get(frame).expect("parked frame").attachment
        })
    };
    let attachment = reopen(&mut h);
    h.settle();
    no_fetch(&mut h);
    h.send(UiMsg::FrameFailed {
        frame,
        attachment,
        reason: "display refused".into(),
    });
    assert_eq!(h.update(|cx| server::parked(cx.editor())), Some(frame));
    lua(&mut h, "ned.opt.language.auto_install = false");
    let attachment = reopen(&mut h);
    h.settle();
    assert!(h.update(|cx| cx.editor().prompts.is_empty()));
    h.send(UiMsg::UiReady { frame, attachment });
    h.send(UiMsg::Input(InputEvent::Focus { frame, focused: true }))
        .settle();
    assert!(h.screen().contains("Install the Batch grammar"), "{}", h.screen());
    h.keys("M-n").settle();
    h.keys("C-x C-f a.clj RET").settle();
    assert!(
        h.screen().contains("Install the Clojure grammar"),
        "{}",
        h.screen()
    );
    h.interrupt().settle();
    h.run("flush grammar decisions", |core| async move {
        core.services().store.flush(Duration::from_secs(5)).await;
    })
    .expect("decisions saved");
    drop(h);

    let mut restarted = start();
    for file in ["a.clj", "b.bat"] {
        restarted.keys(&format!("C-x C-f {file} RET")).settle();
        assert!(
            restarted.update(|cx| cx.editor().prompts.is_empty()),
            "{}",
            restarted.screen()
        );
    }
    no_fetch(&mut restarted);
}

fn selected_file(h: &mut Harness, name: &str) -> ned_text::Selection {
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed
            .focused_view(ed.focused_frame().expect("frame"))
            .expect("window");
        let buffer = ed.views[view].buffer;
        ed.flush(buffer);
        assert_eq!(ed.buffers.by_name(name), Some(buffer));
        *ed.views[view].sels.primary()
    })
}

#[test]
fn dropped_files_open_in_order_in_the_receiving_frame() {
    use ned_core::server::{self, Frontend};
    use ned_display::LifecycleEvent;

    let mut h = harness_with(&[
        ("a.txt", "alpha"),
        ("gone/missing.txt", "moved"),
        ("b.txt", "bravo"),
    ]);
    let (frame, attachment, other) = h.update(|cx| {
        let frame = server::current(cx.editor()).expect("first frame");
        let other = server::open_new_frame(cx, Frontend::Gui, None).expect("second frame");
        assert_eq!(server::current(cx.editor()), Some(other));
        (frame, cx.editor().frames[frame].attachment, other)
    });
    let paths = vec![h.path("a.txt"), h.path("gone/missing.txt"), h.path("b.txt")];
    h.queue(UiMsg::Lifecycle(LifecycleEvent::DroppedFiles {
        frame,
        attachment,
        paths,
    }));
    std::fs::rename(h.path("gone"), h.path("moved")).expect("move the dropped file's parent");
    h.settle();
    assert_eq!(h.buffer("a.txt"), "alpha");
    assert!(!h.path("gone").exists());
    assert!(h.update(|cx| cx.editor().buffers.by_name("missing.txt").is_none()));
    assert_eq!(h.buffer("b.txt"), "bravo");
    h.update(|cx| {
        let ed = cx.editor();
        for (frame, name) in [(frame, "b.txt"), (other, "scratch")] {
            let view = server::client_window(ed, frame).expect("selected window");
            assert_eq!(ed.buffers.by_name(name), Some(ed.views[view].buffer));
        }
    });
}

#[test]
fn a_drop_waits_for_a_macro_to_edit_and_save_its_own_file() {
    use ned_core::command::{
        CmdFlags, Handler,
        kbd_macro::{self, KbdMacro},
    };
    use ned_display::LifecycleEvent;

    let mut h = harness_with(&[("notes.txt", "notes\n"), ("drop.txt", "keep\n")]);
    common::define(
        &mut h,
        "test.wait",
        Handler::Async(|core, inv, _| common::sleep_then_insert(core, inv, 100, "x")),
        CmdFlags::empty(),
        "<f9>",
    );
    h.keys("C-x C-f notes.txt RET").settle();
    let (frame, attachment) = h.update(|cx| {
        let keys = KbdMacro::parse("<f9> y C-x C-s").expect("macro");
        // The drop arrives behind the first round's keys and ahead of the second round.
        kbd_macro::call_macro(cx, &keys, Some(2), false, None).expect("start");
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("frame");
        (frame, ed.frames[frame].attachment)
    });
    assert!(!h.core().activity().gate_open);
    h.send(UiMsg::Lifecycle(LifecycleEvent::DroppedFiles {
        frame,
        attachment,
        paths: vec![h.path("drop.txt")],
    }));
    selected_file(&mut h, "notes.txt");
    h.advance(std::time::Duration::from_millis(100)).settle();
    assert_eq!(h.fixture().read("notes.txt").as_deref(), Some("xyxynotes\n"));
    assert_eq!(h.fixture().read("drop.txt").as_deref(), Some("keep\n"));
    selected_file(&mut h, "drop.txt");
}

#[test]
fn an_edit_session_from_the_tree_selects_the_range_in_the_main_window() {
    use ned_base::{CallerId, CancelToken, FileLocation};
    use ned_core::edit_session::{self, Placement};
    use ned_core::files::location::VisitPosition;

    let mut h = harness_with(&[("main.cpp", "one\ntwo\nthree\nfour")]);
    h.keys("M-x dir.side RET");
    let path = h.path("main.cpp");
    let at = VisitPosition::InPath(FileLocation::Lines { first: 2, last: 3 });
    let result = h.run("editor.wait", move |core| async move {
        edit_session::wait_at(
            &core,
            path,
            CallerId::default(),
            Some(at),
            Placement::Selected,
            &CancelToken::never(),
        )
        .await
    });
    assert!(result.is_none(), "waiting for the user");
    assert_eq!(selected_file(&mut h, "main.cpp").range(), Some(4..14));
    h.keys("C-c C-k");
}

#[test]
fn quit_stops_a_hex_save_waiting_for_the_target_after_the_input_gate_opens() {
    use ned_base::CancelToken;
    use ned_core::files::save::write_turn;

    let mut h = harness_with(&[("file.txt", "original\n")]);
    h.keys("C-x C-f file.txt RET").settle();
    h.type_text("draft ").keys("M-x hex.mode RET").settle();
    let path = h.path("file.txt");
    let turn = h
        .run("hold target", move |core| async move {
            let stat = core.services().vfs.stat(&path).await.expect("file");
            write_turn(&core, &path, Some(&stat), &CancelToken::never()).await
        })
        .expect("turn ready")
        .expect("target");
    h.keys("4 1 C-x C-s").advance(std::time::Duration::from_secs(1));
    let hex = buffer_id(&h, "file.txt (hex)");
    assert!(h.core().activity().gate_open);
    assert!(h.update(|cx| ned_core::files::save::save_in_progress(
        cx.editor().buffers.get(hex).expect("hex view")
    )));
    h.interrupt();
    drop(turn);
    h.settle();
    assert_eq!(std::fs::read(h.path("file.txt")).expect("file"), b"original\n");
    assert_eq!(h.buffer("file.txt"), "draft original\n");
    assert!(h.update(|cx| cx.editor().buffers.get(hex).expect("hex view").modified()));
}

#[test]
fn hex_typing_maps_the_cursors_together_and_undo_restores_both_columns() {
    use ned_text::{RegionState, Selection};

    let mut h = harness_with(&[("bulk.bin", &"abcdefghijklmnop".repeat(10_000))]);
    h.keys("M-x hex.find_file RET bulk.bin RET").settle();
    let hex = buffer_id(&h, "bulk.bin (hex)");
    let before = h.buffer("bulk.bin (hex)");
    let (view, version) = h.update(|cx| {
        let ed = cx.editor();
        ed.flush(hex);
        let view = ed.view_showing(hex).expect("hex window");
        let mut points = vec![Selection::at(10), Selection::at(12)];
        points.extend((1..10_000).map(|row| Selection::at(row * 68 + 10)));
        let sels = &mut ed.views[view].sels;
        sels.assign(&points, 0, RegionState::Inactive, false);
        (view, sels.version())
    });
    h.keys("4").settle();
    h.update(|cx| {
        let ed = cx.editor();
        ed.flush(hex);
        let sels = &ed.views[view].sels;
        assert_eq!(sels.len(), 10_001);
        // Mapping, merging touching heads and advancing the cursors each bump the version.
        assert!(
            sels.version() <= version + 3,
            "a flush per cell remaps all cursors"
        );
    });
    let after = h.buffer("bulk.bin (hex)");
    assert_eq!(&after[10..14], "4142");
    assert_eq!(&after[51..53], "AB");
    assert_eq!(after.matches("Abcdefghijklmnop").count(), 9_999);
    h.keys("C-/").settle();
    assert_eq!(h.buffer("bulk.bin (hex)"), before);
}

#[test]
fn hex_locations_from_the_tree_follow_new_and_reused_views() {
    // The last row arrives after the initial 256 KiB.
    let mut h = harness_with(&[("bytes.bin", &"0123456789abcdef".repeat(16_385))]);
    for (tree, line) in [("dir.side", 16_385), ("dir.side_focus", 3)] {
        h.keys(&format!("M-x {tree} RET M-x hex.find_file RET"));
        h.type_text(&format!("bytes.bin:{line}")).keys("RET");
        let head = selected_file(&mut h, "bytes.bin (hex)").head;
        let bytes = buffer_id(&h, "bytes.bin (hex)");
        let row = h.update(|cx| {
            cx.editor()
                .buffers
                .get(bytes)
                .expect("hex view")
                .text()
                .line_of(head)
        });
        assert_eq!(row + 1, line);
    }
}

#[test]
fn an_empty_refresh_cannot_take_away_live_results_edits() {
    use ned_core::list::{editable, provider};

    let mut h = harness_with(&[("notes.txt", "foo\n")]);
    h.keys("C-x C-f notes.txt RET M-x search.lines RET foo RET")
        .settle();
    let list = buffer_id(&h, "Results");
    // Delay the refresh after starting its generation, while the old rows are visible.
    let start = |h: &mut Harness| {
        h.update(|cx| {
            let (_, token) = provider::begin(cx.editor(), list).expect("the list");
            let provider = cx
                .editor()
                .buffers
                .get(list)
                .expect("the list")
                .provider
                .clone()
                .expect("a provider");
            (
                provider.refresh(cx.core(), list, ned_core::buffer::Refresh::User),
                token,
            )
        })
    };
    let (refresh, token) = start(&mut h);
    // Stop after reading the fields, before the edit session takes ownership of the rows.
    h.run("interrupt edit setup", move |core| async move {
        assert!(editable::start(&core, list).now_or_never().is_none());
    })
    .expect("edit setup interrupted");
    assert!(!h.update(|cx| editable::is_editing(cx.editor(), list)));
    assert!(
        !token.is_cancelled(),
        "interrupting edit setup must leave the search running"
    );
    h.keys("M-x list.edit_toggle RET").settle();
    assert!(token.is_cancelled());
    assert!(h.update(|cx| editable::is_editing(cx.editor(), list)));
    lua(
        &mut h,
        r#"
        local b = ned.buffer.get("Results")
        b:insert(b:text():find(":foo", 1, true) + 1, "X")
    "#,
    );
    h.settle();
    assert_eq!(h.buffer("notes.txt"), "fXoo\n");
    let result = h.run("finish refresh", |_| refresh).expect("refresh finished");
    assert!(result.is_err());
    // A fresh generation that reaches the zero-hit finalizer must also leave the session alone.
    let (empty, _) = start(&mut h);
    assert!(h.run("empty refresh", |_| empty).expect("finished").is_err());
    assert!(h.update(|cx| editable::is_editing(cx.editor(), list)));
    h.keys("M-x list.edit_abort RET").settle();
    assert_eq!(h.buffer("notes.txt"), "foo\n");
}

#[test]
fn dropping_the_wait_for_an_abort_leaves_the_list_its_source_and_the_file_agreeing() {
    use ned_core::list::editable;

    let mut h = harness_with(&[("notes.txt", "foo\n")]);
    h.keys("C-x C-f notes.txt RET M-x search.lines RET foo RET")
        .settle();
    let list = buffer_id(&h, "Results");
    let rows = h.buffer("Results");
    h.keys("M-x list.edit_toggle RET").settle();
    lua(
        &mut h,
        r#"
        local b = ned.buffer.get("Results")
        b:insert(b:text():find(":foo", 1, true) + 1, "X")
    "#,
    );
    h.settle();
    assert_eq!(h.buffer("notes.txt"), "fXoo\n");
    let committed = h
        .run("abort", move |core| async move {
            // Start the commit before the source has finished reverting.
            assert!(editable::abort(&core, list).now_or_never().is_none());
            editable::commit(&core, list).await
        })
        .expect("ended");
    h.settle();
    assert!(committed.is_err(), "{committed:?}");
    assert!(!h.update(|cx| editable::is_editing(cx.editor(), list)));
    assert_eq!(h.buffer("Results"), rows);
    assert_eq!(h.buffer("notes.txt"), "foo\n");
    assert_eq!(
        lua(&mut h, "return ned.buffer.get('notes.txt').modified"),
        Value::Bool(false)
    );
    assert_eq!(
        std::fs::read_to_string(h.path("notes.txt")).expect("the file"),
        "foo\n"
    );
}

/// No US-layout key types `é`.
fn e_acute() -> ned_display::KeyInput {
    ned_display::KeyInput {
        code: Box::from("Digit2"),
        logical: ned_display::Logical::Char(Box::from("é")),
        text: Some(Box::from("é")),
        text_all_mods: Some(Box::from("é")),
        unmodified: ned_display::Logical::Char(Box::from("é")),
        location: ned_display::Location::Standard,
        mods: Mods::empty(),
        pressed: true,
        repeat: false,
        press: Default::default(),
    }
}

#[test]
fn a_keyboard_macro_replays_keys_and_text_no_us_key_types() {
    let mut h = harness();
    h.keys("<f3>");
    h.send(UiMsg::Input(InputEvent::Key {
        seq: InputSeq::default(),
        key: e_acute(),
        chord: ned_display::KeyOrText::Text(Box::from("é")),
        interrupt: None,
        bypassed: false,
        origin: ned_display::InputOrigin::Interactive,
    }));
    h.keys("a");
    h.send(UiMsg::Input(InputEvent::Text {
        seq: InputSeq::default(),
        text: Box::from("仮"),
        source: TextSource::Ime,
    }));
    h.keys("<f4>");
    assert_eq!(h.buffer("scratch"), "éa仮", "the definition typed them");
    h.keys("C-u 2 <f4>");
    assert_eq!(
        h.buffer("scratch"),
        "éa仮éa仮éa仮",
        "the replay typed the key, the US key and the input method's text again"
    );
}

/// Each row occupies an empty line until its text is materialized.
struct Rows(Vec<String>);

impl ned_core::buffer::external::ExternalText for Rows {
    fn content_seq(&self) -> u64 {
        1
    }

    fn materialize(
        &self,
        base: &ned_text::Text,
        at: ned_base::Version,
        rows: Option<std::ops::Range<u32>>,
        _cancel: &ned_base::CancelToken,
    ) -> ned_text::PreparedChange {
        let rows = rows.unwrap_or(0..u32::MAX);
        let mut new = String::new();
        for (i, line) in self.0.iter().enumerate() {
            let read = u32::try_from(i).is_ok_and(|i| rows.contains(&i));
            let shown = base.line_range(u32::try_from(i).unwrap_or(u32::MAX));
            if read {
                new.push_str(line);
            } else {
                new.push_str(&base.slice(shown).to_cow());
            }
            new.push('\n');
        }
        ned_text::PreparedChange::from_text(base, at, ned_text::Text::from(new.as_str()))
    }
}

#[test]
fn isearch_reads_the_rows_of_an_external_text_before_it_decides() {
    let mut h = harness();
    let rows: Vec<String> = std::iter::once("marker".to_owned())
        .chain((1..2000).map(|i| format!("row {i}")))
        .collect();
    let unread = "\n".repeat(rows.len());
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("scratch").expect("the scratch buffer");
        cx.edit(b)
            .expect("writable")
            .insert(0, &unread)
            .expect("inserted");
        ned_core::edit::commit::commit_buffer(cx, b);
        let ed = cx.editor();
        let external: std::sync::Arc<dyn ned_core::buffer::external::ExternalText> =
            std::sync::Arc::new(Rows(rows));
        ed.buffers.get_mut(b).expect("the buffer").ext.insert(external);
    });
    h.keys("M->");
    h.keys("C-r m a r k e r RET");
    assert_eq!(
        h.buffer("scratch").lines().next(),
        Some("marker"),
        "the rows the search read went into the buffer"
    );
    let head = h.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("a frame");
        let view = ed.focused_view(frame).expect("a window");
        ed.views[view].sels.primary().head
    });
    assert_eq!(
        head, 0,
        "point at the match far up the unread rows, not a failure"
    );
}

fn settings_file(h: &Harness, text: &str) -> std::path::PathBuf {
    let config = h.isolation().dirs().config();
    std::fs::create_dir_all(config).expect("the configuration directory");
    let path = config.join(ned_core::help::SETTINGS_FILE);
    std::fs::write(&path, text).expect("settings.toml");
    path
}

fn with_settings(text: &str) -> Harness {
    let mut h = harness();
    settings_file(&h, text);
    let config = h.isolation().dirs().config().to_path_buf();
    let report = h
        .run("settings", move |core| async move {
            ned_lua::unit::run_settings(&core, &config).await
        })
        .flatten()
        .expect("settings loaded");
    assert!(report.ok(), "{:?}", report.lines());
    h
}

#[test]
fn lua_reset_uses_the_saved_choice_even_after_removing_the_key() {
    let mut h = with_settings("[git]\nconfirm_rewrite = false\n");
    assert_eq!(
        lua(&mut h, "return ned.opt.git.confirm_rewrite"),
        Value::Bool(false)
    );
    for enabled in [true, false] {
        h.keys(&format!(
            "M-x settings.change RET git.confirm_rewrite RET {enabled} RET"
        ))
        .settle()
        .keys("M-x settings.save RET y")
        .settle();
        assert!(
            h.echo().is_some_and(|s| s.starts_with("Saved 1 setting")),
            "{}",
            h.screen()
        );
        let text =
            std::fs::read_to_string(h.isolation().dirs().config().join("settings.toml")).expect("saved");
        assert_eq!(text.contains("confirm_rewrite"), !enabled);
        let result = lua(
            &mut h,
            r#"
            ned.opt.git.confirm_rewrite = not ned.opt.git.confirm_rewrite
            ned.option.reset("git.confirm_rewrite")
            return ned.opt.git.confirm_rewrite
        "#,
        );
        assert_eq!(result, Value::Bool(enabled));
    }
}

#[test]
fn bare_settings_save_compares_against_the_skipped_file_without_applying_it() {
    let mut h = harness();
    h.update(|cx| {
        cx.editor().ext.insert(ned_core::editor::StartupInfo {
            bare: true,
            safe: false,
        });
    });
    let path = settings_file(&h, "[frame]\nopacity = 70\n[user]\nflag = true\n");
    assert_eq!(lua(&mut h, "return ned.opt.frame.opacity"), Value::Int(100));
    h.keys("M-x settings.change RET frame.opacity RET 73 RET")
        .settle()
        .keys("M-x settings.save RET y")
        .settle();
    let saved = std::fs::read_to_string(path).expect("saved");
    assert!(
        saved.contains("opacity = 73") && saved.contains("flag = true"),
        "{saved}"
    );
    let flag = lua(
        &mut h,
        r#"
        ned.option.define { name = "user.flag", type = ned.t.bool, default = false, doc = "A flag." }
        return ned.opt.user.flag
    "#,
    );
    assert_eq!(flag, Value::Bool(false));
}

#[test]
fn correcting_a_rejected_shell_rule_survives_restart() {
    let original = "[dir.guess_shell]\n'[' = 'bad'\n'log' = 'tail' # keep\n";
    let mut h = with_settings(original);
    assert_eq!(lua(&mut h, "return ned.opt.dir.guess_shell.log"), Value::Nil);
    h.keys("M-x settings.change RET dir.guess_shell RET").settle();
    let prompt = lua(&mut h, "return ned.buffer.current():text()");
    assert!(
        prompt
            .as_str()
            .is_some_and(|s| s.contains("bad") && s.contains("tail"))
    );
    h.keys("C-a C-k")
        .type_text("log = tail, py = my-python")
        .keys("RET")
        .settle();
    h.keys("M-x settings.save RET").settle();
    let hand = format!("{original}'[a' = 'also bad'\n");
    let path = settings_file(&h, &hand);
    h.keys("y").settle();
    assert_eq!(std::fs::read_to_string(&path).expect("unchanged"), hand);
    settings_file(&h, original);
    h.keys("M-x settings.save RET y").settle();
    let saved = std::fs::read_to_string(path).expect("saved");
    assert!(saved.contains("# keep") && !saved.contains("bad"), "{saved}");
    let mut restarted = with_settings(&saved);
    assert_eq!(
        lua(&mut restarted, "return ned.opt.dir.guess_shell.py"),
        Value::from("my-python")
    );
    assert_eq!(
        lua(&mut restarted, "return ned.opt.dir.guess_shell.log"),
        Value::from("tail")
    );
}

#[test]
fn saved_limits_and_formatting_options_survive_a_restart() {
    use ned_core::help::{SettingChange, save_settings};
    let options = [
        ("man.width_max", Value::Bool(false)),
        ("ui.fill_column", Value::Bool(false)),
        ("format.with", Value::from("server")),
        ("lsp.format_on_save", Value::Bool(true)),
    ];
    let mut h = harness();
    let changes = options.clone().map(|(name, value)| SettingChange {
        option: name.into(),
        previous: None,
        value,
        reset: false,
    });
    let saved = h
        .run(
            "save",
            move |core| async move { save_settings(&core, &changes).await },
        )
        .expect("the save ran")
        .expect("the settings are saved");
    assert_eq!(saved.refused, []);
    let text = std::fs::read_to_string(&saved.path).expect("settings.toml");

    let mut next = harness();
    let config = next.isolation().dirs().config().to_path_buf();
    settings_file(&next, &text);
    let reports = next
        .run("startup", move |core| async move {
            ned_lua::unit::run_startup(&core, &config).await
        })
        .expect("the startup files ran");
    for report in &reports {
        assert!(
            report.ok() && report.diagnostics.is_empty(),
            "{:?}",
            report.lines()
        );
    }
    next.update(|cx| {
        for (name, saved) in options {
            let id = cx.editor().reg.options.id(name).expect("the option");
            let (value, ..) = ned_core::option::store::origin(cx.editor(), id, None, None);
            assert_eq!(value, saved, "{name}");
        }
    });
}
