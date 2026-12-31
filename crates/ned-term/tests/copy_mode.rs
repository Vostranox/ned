// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs and reads the files they write, never on the core"
)]

mod common;
mod poll;

mod copy {
    use std::sync::Arc;

    use ned_app::headless::Harness;
    use ned_base::BufferId;
    use ned_core::buffer::external::materialize;
    use ned_core::value::Value;
    use ned_display::{LifecycleEvent, TermState, UiMsg};
    use ned_term::manager::{self, TermInput};

    use crate::common::{
        clipboard, copy_keys, engine, harness, newest_kill, open, point, state, wait_screen,
    };
    use crate::poll::wait;

    fn point_line(h: &mut Harness, b: BufferId) -> String {
        let (line, _) = point(h, b);
        h.update(|cx| {
            let text = cx.editor().buffers.get(b).expect("the buffer").text().clone();
            text.slice(text.line_range(line)).to_cow().into_owned()
        })
    }

    #[test]
    fn the_edit_menu_selects_and_copies_live_terminal_output() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let b = open(
            &mut h,
            "menu",
            "stty raw -echo && printf 'first\\r\\nlast\\r\\n' && exec cat > keys",
        );
        assert!(wait_screen(&mut h, b, "last"));
        for mode in [TermState::Char, TermState::Passthrough] {
            h.update(|cx| manager::set_state(cx, b, mode))
                .expect("live terminal");
            h.send(UiMsg::Lifecycle(LifecycleEvent::Command("select.buffer")));
            assert_eq!(state(&mut h, b), Some(TermState::Copy));
            h.send(UiMsg::Lifecycle(LifecycleEvent::Command("clipboard.copy")));
            assert!(wait(&mut h, |h| state(h, b) == Some(mode)
                && clipboard(h).is_some_and(|text| text.contains("first\nlast"))));
        }
        h.keys("C-u");
        assert!(wait(&mut h, |h| h.fixture().read("keys").as_deref() == Some("\x15")));
    }

    #[test]
    fn copying_the_last_word_after_a_wrap_keeps_both_ends_of_the_selection() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let script = format!("echo '{} final'; read line", "x".repeat(73));
        let b = open(&mut h, "wrap", &script);
        assert!(wait_screen(&mut h, b, "final"));
        let shared = h
            .update(|cx| manager::terminal(cx.editor(), b))
            .expect("terminal");
        assert_eq!(shared.size().cols, 80);
        h.keys("M-m [ g e <");
        assert_eq!(point(&mut h, b), (0, 74));
        h.keys("n o");
        assert_eq!(point(&mut h, b), (0, 79));
        let frame = h.update(|cx| cx.editor().focused_frame()).expect("frame");
        h.send(UiMsg::Resize {
            frame,
            size_px: (40 * 8, 24 * 20),
            scale: 1.0,
        });
        assert!(wait(&mut h, |_| shared.size().cols == 40));
        h.keys("l");
        assert_eq!(newest_kill(&mut h).as_deref(), Some("final"));
    }

    #[test]
    fn the_region_follows_its_cells_through_output_and_reflow() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let long = "w".repeat(70);
        let script = format!(
            "echo {long}; i=0; while [ $i -lt 30 ]; do echo line$i; i=$((i+1)); done; \
             while read l; do echo \"echoed $l\"; done"
        );
        let b = open(&mut h, "follow", &script);
        assert!(wait_screen(&mut h, b, "line29"));
        h.keys("M-m [ g e a a a a a a j n o");
        assert_eq!(point_line(&mut h, b), "line5");
        for i in 0..40 {
            h.update(|cx| manager::send(cx, b, TermInput::Text(Arc::from(format!("more{i}\n")))))
                .expect("the program reads");
        }
        let echoed = wait(&mut h, |h| {
            let read = h.run(
                "materialize",
                move |core| async move { materialize(&core, b).await },
            );
            read.and_then(Result::ok)
                .is_some_and(|(text, _)| text.slice(0..text.len()).to_cow().contains("echoed more39"))
        });
        assert!(echoed, "the program echoed every line below the pinned view");
        assert_eq!(
            point_line(&mut h, b),
            "line5",
            "a fresh read keeps the region where it was"
        );
        let frame = h.update(|cx| cx.editor().focused_frame()).expect("a frame");
        h.send(UiMsg::Resize {
            frame,
            size_px: (40 * 8, 24 * 20),
            scale: 1.0,
        });
        let shared = h
            .update(|cx| manager::terminal(cx.editor(), b))
            .expect("the terminal");
        assert!(wait(&mut h, |_| shared.size().cols < 50), "the terminal reflowed");
        h.keys("l");
        assert_eq!(
            newest_kill(&mut h).as_deref(),
            Some("line5"),
            "the region kept its text"
        );
    }

    fn scrollbar(h: &mut Harness, b: BufferId) -> ned_vt::Scrollbar {
        let shared = h
            .update(|cx| manager::terminal(cx.editor(), b))
            .expect("the terminal");
        shared.with_backend(|vt| ned_vt::TerminalBackend::scrollbar(vt))
    }

    #[test]
    fn a_region_keeps_its_text_while_the_scrollback_is_pruned() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        h.update(|cx| {
            let option = cx
                .editor()
                .reg
                .options
                .id("terminal.scrollback_bytes")
                .expect("the option");
            ned_core::option::store::set_now(
                cx,
                ned_core::option::store::SetRequest {
                    option,
                    scope: ned_core::option::OptScope::Global,
                    value: Some(Value::Int(256 << 10)),
                    source: ned_core::option::provenance::Source::Session,
                },
            )
        })
        .expect("a small scrollback");
        let b = open(
            &mut h,
            "pruned",
            "i=0; while [ $i -lt 6000 ]; do echo row$i; i=$((i+1)); done; echo 'the words kept'; \
             i=0; while [ $i -lt 10 ]; do echo tail$i; i=$((i+1)); done; \
             while read n; do i=0; while [ $i -lt $n ]; do echo more$i; i=$((i+1)); done; echo done-$n; done",
        );
        assert!(wait_screen(&mut h, b, "tail9"));
        // The scrollback is full. Adding a third of the current row count prunes rows far above the region.
        let more = scrollbar(&mut h, b).total / 3;
        h.keys("M-m [ C-r");
        h.keys("w o r d s RET n o");
        assert_eq!(point_line(&mut h, b), "the words kept");
        h.update(|cx| manager::send(cx, b, TermInput::Text(Arc::from(format!("{more}\n")))))
            .expect("the program reads");
        let done = format!("done-{more}");
        let printed = wait(&mut h, |h| {
            let read = h.run(
                "materialize",
                move |core| async move { materialize(&core, b).await },
            );
            read.and_then(Result::ok)
                .is_some_and(|(text, _)| text.slice(0..text.len()).to_cow().contains(done.as_str()))
        });
        assert!(printed, "the program printed {more} rows more");
        h.keys("l");
        assert_eq!(
            newest_kill(&mut h).as_deref(),
            Some("words kept"),
            "rows pruned above the region left it its text"
        );
    }
}
