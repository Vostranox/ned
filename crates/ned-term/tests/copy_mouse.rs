// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A queued pointer event belongs to the buffer under the pointer when the event was sent.
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs and reads the files they write, never on the core"
)]

mod common;
mod poll;

mod copy {
    use std::sync::Arc;

    use ned_app::headless::{Harness, HarnessOpts, ext};
    use ned_base::{BufferId, InputSeq};
    use ned_display::{
        FrameSnap, InputEvent, Mods, MouseButton, PointerKind, TermState, UiMsg, ViewContent, ViewSnap,
        hit_test,
    };
    use ned_term::manager;

    use crate::common::{engine, name_of, newest_kill, open, state};
    use crate::poll::wait;

    fn harness() -> Harness {
        Harness::new(HarnessOpts {
            services: ext::services("term"),
            files: vec![
                ("src/main.rs".to_owned(), "a line of main\n".repeat(20)),
                ("src/lib.rs".to_owned(), "a line of lib\n".repeat(20)),
            ],
            ..HarnessOpts::default()
        })
        .expect("a harness")
    }

    fn screen_has(h: &mut Harness, b: BufferId, text: &str) -> bool {
        let name = name_of(h, b);
        let args = vec![
            ned_core::value::Value::Str(Arc::from(name)),
            ned_core::value::Value::Str(Arc::from(text)),
            ned_core::value::Value::Int(10_000),
        ];
        ext::term::call(h, "wait_screen", args).expect("a wait") == ned_core::value::Value::Bool(true)
    }

    fn term_view(h: &Harness) -> &ViewSnap {
        h.snapshot().frames[0]
            .views
            .iter()
            .find(|v| matches!(v.content, ViewContent::Terminal(_)))
            .expect("a terminal window")
    }

    fn at(h: &Harness, kind: PointerKind, row: u16, col: u16, mods: Mods) -> UiMsg {
        at_view(&h.snapshot().frames[0], term_view(h), kind, row, col, mods)
    }

    fn at_view(
        frame: &FrameSnap,
        view: &ViewSnap,
        kind: PointerKind,
        row: u16,
        col: u16,
        mods: Mods,
    ) -> UiMsg {
        let x = view.geom.rect.x as f32
            + view.geom.text_x() as f32
            + (f32::from(col) + 0.5) * view.geom.grid().px();
        let y = view.geom.rect.y as f32
            + view
                .header
                .as_ref()
                .map_or(0.0, |header| f32::from(header.height))
            + (f32::from(row) + 0.5) * f32::from(view.geom.cell_h);
        let hit = hit_test(frame, x, y).expect("a hit");
        assert_eq!(hit.view, Some(view.id));
        assert_eq!(hit.area, ned_display::HitArea::Terminal);
        UiMsg::Input(InputEvent::Pointer {
            seq: InputSeq::default(),
            frame: frame.id,
            kind,
            hit: Some(hit),
            pos: (x, y),
            mods,
        })
    }

    fn press(clicks: u8) -> PointerKind {
        PointerKind::Press {
            button: MouseButton::Left,
            clicks,
        }
    }

    const RELEASE: PointerKind = PointerKind::Release {
        button: MouseButton::Left,
    };

    #[test]
    fn a_middle_click_in_another_terminal_waits_for_the_released_drag() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let file = h.fixture().dir().join("pasted");
        let script = format!(
            "stty raw -echo && printf ready && exec cat > '{}'",
            file.display()
        );
        let mut spec = crate::common::spec(&h, "target", &script);
        spec.placement = manager::Placement::Window;
        let target = h.update(|cx| manager::spawn(cx, spec)).expect("target");
        h.settle();
        assert!(screen_has(&mut h, target, "ready"));
        // The drag starts on row zero, even if the shell printed a startup warning.
        let source = open(
            &mut h,
            "source",
            "printf '\\033[H\\033[2Jalpha beta gamma\\n'; read x",
        );
        assert!(screen_has(&mut h, source, "alpha beta gamma"));
        let (from, to) = h.update(|cx| {
            ned_core::clipboard::write_selection(
                cx,
                ned_display::ClipSelection::Primary,
                Arc::from("old"),
                ned_display::WriteOpts::default(),
            );
            let ed = cx.editor();
            (
                ed.view_showing(source).expect("source"),
                ed.view_showing(target).expect("target"),
            )
        });
        let frame = &h.snapshot().frames[0];
        let event = |id, kind, col| {
            let view = frame.views.iter().find(|v| v.id == id).expect("visible");
            at_view(frame, view, kind, 0, col, Mods::empty())
        };
        let middle = PointerKind::Press {
            button: MouseButton::Middle,
            clicks: 1,
        };
        let down = event(from, press(1), 6);
        let moved = event(from, PointerKind::Move, 10);
        let up = event(from, RELEASE, 10);
        let paste = event(to, middle, 1);
        // Both events run before the copy task's first poll.
        h.send(down).send(moved).queue(up).send(paste);
        assert_eq!(state(&mut h, source), Some(TermState::Char));
        assert_eq!(newest_kill(&mut h).as_deref(), Some("beta"));
        file_holds(&mut h, &file, "beta").expect("only the new selection");
    }

    fn tracking(h: &mut Harness) -> (BufferId, std::path::PathBuf) {
        tracking_mode(h, "reports", 1000)
    }

    fn tracking_mode(h: &mut Harness, name: &str, mode: u16) -> (BufferId, std::path::PathBuf) {
        let file = h.fixture().dir().join(name);
        let script = format!(
            "stty raw -echo && printf '\\033[?{mode}h\\033[?1006h' && printf ready && exec cat > '{}'",
            file.display()
        );
        let b = open(h, name, &script);
        assert!(screen_has(h, b, "ready"));
        (b, file)
    }

    #[test]
    fn the_rest_of_a_picker_click_neither_reports_nor_copies_a_terminal_word() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let (b, file) = tracking(&mut h);
        let before = newest_kill(&mut h);
        for mods in [Mods::empty(), Mods::SHIFT] {
            h.update(|cx| ned_core::list::mouse::followed(cx.editor()));
            for kind in [press(2), RELEASE] {
                let event = at(&h, kind, 0, 2, mods);
                h.send(event);
            }
        }
        h.settle();
        assert_eq!(state(&mut h, b), Some(TermState::Char));
        assert_eq!(newest_kill(&mut h), before);
        for kind in [press(1), RELEASE] {
            let event = at(&h, kind, 0, 2, Mods::empty());
            h.send(event);
        }
        h.update(|cx| manager::send(cx, b, manager::TermInput::Text(Arc::from("end"))))
            .expect("send end marker");
        file_holds(&mut h, &file, "\x1b[<0;3;1M\x1b[<0;3;1mend").expect("only the fresh click");
    }

    #[test]
    fn a_press_in_a_second_program_ends_the_first_one_s_press() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let tracked = |file: &std::path::Path| {
            format!(
                "stty raw -echo && printf '\\033[?1002h\\033[?1006h' && printf ready && exec cat > '{}'",
                file.display()
            )
        };
        let first_file = h.fixture().dir().join("first");
        let mut spec = crate::common::spec(&h, "first", &tracked(&first_file));
        spec.placement = manager::Placement::Window;
        let first = h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
        h.settle();
        assert!(screen_has(&mut h, first, "ready"));
        let second_file = h.fixture().dir().join("second");
        let second = open(&mut h, "second", &tracked(&second_file));
        assert!(screen_has(&mut h, second, "ready"));
        let id = h.update(|cx| cx.editor().view_showing(second)).expect("popup");
        let view_of = |h: &Harness, popup: bool| {
            h.snapshot().frames[0]
                .views
                .iter()
                .find(|v| (v.id == id) == popup && matches!(v.content, ViewContent::Terminal(_)))
                .expect("both terminals are visible")
                .clone()
        };
        // The first program's release went elsewhere; the second gets a whole click.
        for (kind, popup) in [(press(1), false), (press(1), true), (RELEASE, true)] {
            let view = view_of(&h, popup);
            let msg = at_view(&h.snapshot().frames[0], &view, kind, 0, 4, Mods::empty());
            h.send(msg);
        }
        let view = view_of(&h, false);
        let moved = at_view(
            &h.snapshot().frames[0],
            &view,
            PointerKind::Move,
            0,
            9,
            Mods::empty(),
        );
        h.send(moved);
        h.update(|cx| manager::send(cx, first, manager::TermInput::Text(Arc::from("end"))))
            .expect("send the end marker");
        file_holds(&mut h, &first_file, "\x1b[<0;5;1Mend").expect("no drag in the first program");
    }

    #[test]
    fn a_wheel_turned_over_another_buffer_never_reaches_the_terminal_shown_since() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let (_, file) = tracking(&mut h);
        let before = h.update(|cx| {
            cx.editor()
                .create_buffer(ned_core::buffer::BufferSpec::scratch("before the terminal"))
        });
        let frame = &h.snapshot().frames[0];
        let view = term_view(&h);
        let ViewContent::Terminal(term) = &view.content else {
            unreachable!()
        };
        let want = format!("\x1b[<65;{};{}M", term.cols, term.rows);
        let rect = view.geom.rect;
        let hit =
            hit_test(frame, (rect.right() - 1) as f32, (rect.bottom() - 1) as f32).expect("bottom corner");
        let frame = frame.id;
        let turn = |buffer, mods| {
            UiMsg::Input(InputEvent::Wheel {
                seq: InputSeq::default(),
                frame,
                view: hit.view,
                target: hit.target,
                buffer,
                rows: 1.0,
                cols: 0.0,
                discrete: true,
                mods,
            })
        };
        let mut reports = String::new();
        for (case, buffer, mods) in [
            ("Shift", hit.buffer, Mods::SHIFT),
            ("another buffer", Some(before), Mods::empty()),
        ] {
            h.send(turn(buffer, mods)).send(turn(hit.buffer, Mods::empty()));
            reports.push_str(&want);
            file_holds(&mut h, &file, &reports).unwrap_or_else(|err| panic!("{case}: {err}"));
        }
    }

    fn file_holds(h: &mut Harness, file: &std::path::Path, want: &str) -> Result<(), String> {
        let path = ned_core::value::Value::Str(Arc::from(file.to_string_lossy().as_ref()));
        let want = ned_core::value::Value::Str(Arc::from(want));
        if wait(h, |h| {
            ext::term::call(h, "bytes", vec![path.clone()]).as_ref() == Ok(&want)
        }) {
            return Ok(());
        }
        Err(format!("{:?}", ext::term::call(h, "bytes", vec![path])))
    }

    fn middle_click(h: &mut Harness) -> ned_display::ClipReply {
        let requests = crate::common::hold_clipboard(h);
        let press = PointerKind::Press {
            button: MouseButton::Middle,
            clicks: 1,
        };
        let msg = at(h, press, 1, 1, Mods::empty());
        h.send(msg);
        crate::common::clipboard_read(&requests, ned_display::ClipSelection::Primary)
    }

    #[test]
    fn keys_typed_after_a_middle_click_follow_its_paste() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let file = h.fixture().dir().join("pasted");
        let script = format!(
            "stty raw -echo && printf ready && exec cat > '{}'",
            file.display()
        );
        let b = open(&mut h, "primary", &script);
        assert!(screen_has(&mut h, b, "ready"));
        let reply = middle_click(&mut h);
        h.keys("x y");
        reply.send(Ok("PASTED".into())).expect("a pending paste");
        file_holds(&mut h, &file, "PASTEDxy").expect("the paste, then the keys");
    }
}
