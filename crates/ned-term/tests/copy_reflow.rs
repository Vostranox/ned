// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A pending copy must use the originally selected cells or copy nothing.
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs, never on the core"
)]

mod common;
mod poll;

mod reflow {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::ops::Range;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use ned_app::headless::Harness;
    use ned_base::{BufferId, InputSeq, Pos};
    use ned_core::OwnerClass;
    use ned_core::buffer::external::{ExternalApplyHook, materialize};
    use ned_core::command::InvokeOrigin;
    use ned_core::command::dispatch::{ResolvedCall, dispatch, run_outermost};
    use ned_core::registry::Registrar;
    use ned_core::term::TermViewSource;
    use ned_core::{AsyncCx, Cx, Editor};
    use ned_display::{
        InputEvent, KeySeq, LifecycleEvent, Mods, MouseButton, PointerKind, TermOverlay, TermState, UiMsg,
        ViewContent, hit_test,
    };
    use ned_term::manager::{self, TermInput};
    use ned_term::pty_handler::resize_now;
    use ned_term::record::TerminalShared;
    use ned_term::text::{TermText, hold_builds};
    use ned_text::{RegionState, Selection, SelectionSet};
    use ned_vt::{Effects, TermSize, TerminalBackend};

    use crate::common::{clipboard, copy_keys, engine, harness, newest_kill, open, state, wait_screen};
    use crate::poll::{wait, wait_within};

    /// For reads of a history of some megabytes in a debug build, while other tests run.
    const LONG: Duration = Duration::from_secs(60);

    fn send(h: &mut Harness, b: BufferId, text: &str) {
        let text = Arc::from(text);
        h.update(|cx| manager::send(cx, b, TermInput::Text(text)))
            .expect("the program reads");
    }

    fn with_sels<R>(h: &mut Harness, b: BufferId, f: impl FnOnce(&mut SelectionSet) -> R) -> R {
        h.update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let view = ed.view_showing(b).expect("a window");
            f(&mut ed.views.get_mut(view).expect("the window").sels)
        })
    }

    fn sels(h: &mut Harness, b: BufferId) -> (Vec<Selection>, usize, bool) {
        with_sels(h, b, |s| {
            (s.as_slice().to_vec(), s.primary_index(), s.region.is_active())
        })
    }

    fn text(h: &mut Harness, b: BufferId) -> String {
        h.update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let text = ed.buffers.get(b).expect("the buffer").text();
            text.slice(0..text.len()).to_cow().into_owned()
        })
    }

    fn at(h: &mut Harness, b: BufferId, needle: &str) -> Pos {
        let text = text(h, b);
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is not in {text:?}"))
    }

    fn region(mark: Pos, head: Pos) -> Selection {
        Selection {
            head,
            mark: Some(mark),
            goal: None,
        }
    }

    fn select(h: &mut Harness, b: BufferId, sels: &[Selection]) {
        with_sels(h, b, |set| set_regions(set, sels));
    }

    fn set_regions(set: &mut SelectionSet, sels: &[Selection]) {
        while set.len() > 1 {
            set.remove(set.len() - 1);
        }
        set.set(0, sels[0]);
        for s in &sels[1..] {
            let i = set.add(*s);
            set.set_primary(i);
        }
        set.set_region(RegionState::Active);
    }

    /// ConPTY repaints over the reflowed rows shortly after a resize.
    fn reflows_alone(h: &mut Harness) -> bool {
        engine(h) && !ned_platform::RUNNING_ON_WINDOWS
    }

    fn shared(h: &mut Harness, b: BufferId) -> Arc<TerminalShared> {
        h.update(|cx| manager::terminal(cx.editor(), b))
            .expect("the terminal")
    }

    fn materializer(h: &mut Harness, b: BufferId) -> Arc<TermText> {
        h.update(|cx| {
            let buffer = cx.editor().buffers.get(b).expect("the buffer");
            Arc::clone(buffer.ext.get::<Arc<TermText>>().expect("the materializer"))
        })
    }

    fn narrow(term: &Arc<TerminalShared>, cols: u16) {
        let size = term.size();
        resize_now(
            term,
            TermSize::new(cols, size.rows, size.cell_width, size.cell_height),
        );
    }

    fn sels_of(ed: &mut Editor, b: BufferId) -> &mut SelectionSet {
        ed.flush(b);
        let view = ed.view_showing(b).expect("a window");
        &mut ed.views.get_mut(view).expect("the window").sels
    }

    fn read_all(h: &mut Harness, b: BufferId) {
        let read = h.run(
            "materialize",
            move |core| async move { materialize(&core, b).await },
        );
        read.expect("the read ends").expect("the read succeeds");
    }

    fn regions(h: &mut Harness, b: BufferId) -> Vec<String> {
        // A reflow can land between two harness updates, moving both text and selections.
        h.update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let view = ed.view_showing(b).expect("a window");
            let text = ed.buffers.get(b).expect("the buffer").text();
            ed.views[view]
                .sels
                .as_slice()
                .iter()
                .filter_map(Selection::range)
                .map(|r| text.slice(r).to_cow().replace('\n', ""))
                .collect()
        })
    }

    /// Yield to the core and allow time for timers on other threads to fire.
    async fn turns() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    /// `Harness::run` can return while the task sleeps and the editor is idle.
    fn race<T, F>(h: &mut Harness, start: impl FnOnce(AsyncCx) -> F) -> T
    where
        T: 'static,
        F: Future<Output = T> + 'static,
    {
        let output = Rc::new(RefCell::new(None));
        let slot = Rc::clone(&output);
        h.run("race", move |core| {
            let task = start(core);
            async move {
                *slot.borrow_mut() = Some(task.await);
            }
        });
        assert!(wait(h, |_| output.borrow().is_some()), "the race ends");
        output.take().expect("its result")
    }

    fn resolved(core: &AsyncCx, b: BufferId, name: &str) -> ResolvedCall {
        core.read(|r| {
            let ed = r.editor();
            ResolvedCall {
                command: ed.reg.commands.id(name).expect("the command"),
                keys: KeySeq::Keys(Default::default()),
                origin: InvokeOrigin::Key,
                input: Default::default(),
                args: None,
                prefix: None,
                shift_translated: false,
                frame: ed.focused_frame().expect("a frame"),
                view: ed.view_showing(b).expect("a window"),
                press: None,
            }
        })
        .expect("the editor is free")
    }

    fn command(core: &AsyncCx, b: BufferId, name: &str) {
        dispatch(core, resolved(core, b, name));
    }

    fn printed(h: &mut Harness, term: &TerminalShared, needle: &str) -> bool {
        wait(h, |_| {
            term.with_backend(|vt| {
                let total = u32::try_from(vt.scrollbar().total).expect("rows");
                let mut out = String::new();
                let from = total.saturating_sub(u32::from(vt.size().rows));
                vt.read_plain_rows(from..total, false, &mut out)
                    .expect("the screen");
                out.contains(needle)
            })
        })
    }

    const WORDS: &str = "for n in 1 2 3; do printf 'w%.0s' $(seq 70); echo; done; \
                         echo 'some selected words here'; echo 'another line of words'; \
                         while read l; do echo \"got $l\"; done";

    fn words(h: &mut Harness, name: &str) -> BufferId {
        copy_keys(h);
        let b = open(h, name, WORDS);
        assert!(wait_screen(h, b, "another line"));
        h.keys("M-m [");
        read_all(h, b);
        b
    }

    /// Lines of a history over 256 KiB, whose text is built off the core.
    const LINES: usize = 9000;

    fn line(n: usize) -> String {
        format!("row {n:05} the quick brown fox jumps over the lazy dog")
    }

    fn history(h: &mut Harness, name: &str) -> BufferId {
        copy_keys(h);
        let b = open(
            h,
            name,
            &format!(
                "seq -f 'row %05g the quick brown fox jumps over the lazy dog' 1 {LINES}; echo printed; \
                 while read l; do echo \"got $l\"; done"
            ),
        );
        assert!(wait_screen(h, b, "printed"));
        h.keys("M-m [");
        read_all(h, b);
        assert!(text(h, b).len() > 256 << 10, "the text is built off the core");
        b
    }

    fn region_on(text: &str, needle: &str) -> Selection {
        let from = text.find(needle).expect("the needle is in the text");
        region(from, from + needle.len())
    }

    fn whole(ed: &Editor, b: BufferId) -> String {
        let text = ed.buffers.get(b).expect("the buffer").text();
        text.slice(0..text.len()).to_cow().into_owned()
    }

    fn overlay(ed: &Editor, b: BufferId) -> TermOverlay {
        let buffer = ed.buffers.get(b).expect("the buffer");
        let source = buffer
            .ext
            .get::<TermViewSource>()
            .expect("a terminal's view source");
        (*source.overlay).clone()
    }

    fn cursor_row(ed: &Editor, b: BufferId) -> u64 {
        let cursor = overlay(ed, b).cursor.expect("point is on screen");
        assert!(cursor.visible);
        u64::from(cursor.row)
    }

    #[test]
    fn returning_to_the_last_page_keeps_the_reader_still_during_output() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let b = open(
            &mut h,
            "live",
            "seq 100; printf ready; read l; printf '\\nmore\\nlast'; read l",
        );
        assert!(wait_screen(&mut h, b, "ready"));
        let term = shared(&mut h, b);
        h.keys("M-m [");
        let first = term.with_backend(|vt| vt.scrollbar().offset);
        h.send(UiMsg::Lifecycle(LifecycleEvent::Command("view.page_up")));
        h.send(UiMsg::Lifecycle(LifecycleEvent::Command("view.page_down")));
        assert_eq!(h.update(|cx| cursor_row(cx.editor(), b)), 1);
        send(&mut h, b, "x\n");
        assert!(wait(&mut h, |h| text(h, b).contains("last")));
        assert_eq!(term.with_backend(|vt| vt.scrollbar().offset), first);
        assert_eq!(h.update(|cx| cursor_row(cx.editor(), b)), 1);
    }

    #[test]
    fn paging_and_centring_count_the_new_rows_before_the_text_is_rebuilt() {
        let mut h = harness();
        if !reflows_alone(&mut h) {
            return;
        }
        let b = history(&mut h, "pages");
        let term = shared(&mut h, b);
        let held = hold_builds(&materializer(&mut h, b));
        let grid = Arc::clone(&term);
        let (start, seen) = race(&mut h, move |core| async move {
            core.update(|_| narrow(&grid, 40)).expect("the editor is free");
            let start = grid.with_backend(|vt| vt.scrollbar());
            let mut seen = Vec::new();
            for name in [
                "view.page_up",
                "view.page_up",
                "view.page_down",
                "view.recenter_cycle",
            ] {
                run_outermost(&core, resolved(&core, b, name))
                    .await
                    .expect("motion");
                let row = core.read(|r| cursor_row(r.editor(), b)).expect("point");
                seen.push((grid.with_backend(|vt| vt.scrollbar().offset), row));
            }
            assert!(
                core.read(|r| whole(r.editor(), b).contains(&line(3000)))
                    .expect("the old text")
            );
            drop(held);
            (start, seen)
        });
        let page = start.len - 2;
        let centred = start.offset - page + 1 - start.len / 2;
        assert_eq!(
            seen,
            [
                (start.offset - page, start.len - 1),
                (start.offset - 2 * page, start.len - 1),
                (start.offset - page, 1),
                (centred, start.len / 2),
            ]
        );
        assert!(wait_within(&mut h, LONG, |h| !text(h, b).contains(&line(3000))));
        assert_eq!(term.with_backend(|vt| vt.scrollbar().offset), centred);
        assert_eq!(h.update(|cx| cursor_row(cx.editor(), b)), start.len / 2);
    }

    #[test]
    fn a_region_and_a_second_cursor_follow_a_zoom_and_output() {
        let mut h = harness();
        if !reflows_alone(&mut h) {
            return;
        }
        let b = words(&mut h, "zoom");
        let head = at(&mut h, b, "words here");
        with_sels(&mut h, b, |s| {
            s.set(0, Selection::at(head));
        });
        h.settle();
        h.keys("p 8");
        let (set, primary, shown) = sels(&mut h, b);
        assert_eq!((set.len(), shown), (2, true));
        assert_eq!(regions(&mut h, b), ["words", "words"]);
        let frame = h.update(|cx| cx.editor().focused_frame()).expect("a frame");
        let term = shared(&mut h, b);
        for cols in [40, 100, 60] {
            let before = term.size().cols;
            h.send(UiMsg::Resize {
                frame,
                size_px: (cols * 8, 24 * 20),
                scale: 1.0,
            });
            assert!(
                wait(&mut h, |_| term.size().cols != before),
                "the terminal reflowed"
            );
            send(&mut h, b, "more\n");
            assert!(printed(&mut h, &term, "got more"));
            h.settle();
            assert_eq!(regions(&mut h, b), ["words", "words"], "{cols} columns");
            assert_eq!(sels(&mut h, b).1, primary, "{cols} columns");
        }
        h.keys("l");
        assert_eq!(newest_kill(&mut h).as_deref(), Some("words\nwords"));
    }

    #[test]
    fn a_build_whose_width_ended_meanwhile_keeps_the_region() {
        let mut h = harness();
        if !reflows_alone(&mut h) {
            return;
        }
        let b = history(&mut h, "twice");
        let (term, text_of) = (shared(&mut h, b), materializer(&mut h, b));
        let wanted = "03000 the quick brown fox jumps";
        let held = hold_builds(&text_of);
        race(&mut h, move |core| async move {
            core.update(|_| narrow(&term, 40)).expect("the editor is free");
            // The build for 40 columns starts and waits.
            turns().await;
            core.update(|cx| {
                narrow(&term, 30);
                let set = [region_on(&whole(cx.editor(), b), wanted)];
                set_regions(sels_of(cx.editor(), b), &set);
            })
            .expect("the editor is free");
            turns().await;
            drop(held);
        });
        assert!(wait_within(&mut h, LONG, |h| !text(h, b).contains(&line(3000)[..40])));
        h.settle();
        assert!(text(&mut h, b).lines().all(|l| l.len() <= 30), "the last width");
        h.keys("l");
        assert_eq!(newest_kill(&mut h).as_deref(), Some(wanted));
    }

    #[test]
    fn a_region_dismissed_or_replaced_while_the_text_is_built_stays_so() {
        for replaced in [false, true] {
            let mut h = harness();
            if !reflows_alone(&mut h) {
                return;
            }
            let b = history(&mut h, "dismiss");
            let (term, text_of) = (shared(&mut h, b), materializer(&mut h, b));
            let set = [region_on(&text(&mut h, b), "01000 the quick")];
            select(&mut h, b, &set);
            h.settle();
            let held = hold_builds(&text_of);
            race(&mut h, move |core| async move {
                core.update(|_| narrow(&term, 40)).expect("the editor is free");
                turns().await;
                command(&core, b, "terminal.copy_escape");
                turns().await;
                if replaced {
                    core.update(|cx| {
                        let set = [region_on(&whole(cx.editor(), b), "05000 the quick brown")];
                        set_regions(sels_of(cx.editor(), b), &set);
                    })
                    .expect("the editor is free");
                }
                drop(held);
            });
            assert!(wait_within(&mut h, LONG, |h| !text(h, b).contains(&line(1000))));
            h.settle();
            assert_eq!(
                state(&mut h, b),
                Some(TermState::Copy),
                "the first escape drops the region"
            );
            assert_eq!(
                sels(&mut h, b).2,
                replaced,
                "the region is shown only when set again"
            );
            if replaced {
                assert_eq!(regions(&mut h, b), ["05000 the quick brown"]);
            }
        }
    }

    #[test]
    fn a_write_against_a_text_two_reflows_old_names_its_cells() {
        let mut h = harness();
        if !reflows_alone(&mut h) {
            return;
        }
        let b = words(&mut h, "two");
        let term = shared(&mut h, b);
        h.update(|cx| {
            narrow(&term, 40);
            narrow(&term, 13);
            let set = [region_on(&whole(cx.editor(), b), "selected words")];
            set_regions(sels_of(cx.editor(), b), &set);
        });
        h.settle();
        assert_eq!(regions(&mut h, b), ["selected words"]);
        assert!(text(&mut h, b).contains("some selected\n words here"));
        h.keys("l");
        assert_eq!(newest_kill(&mut h).as_deref(), Some("selected words"));
    }

    #[test]
    fn an_end_of_a_region_has_the_line_break_of_the_last_row_only_when_it_was_selected() {
        for (needle, copied) in [("word", "word"), ("word\n", "word\n")] {
            for below in [false, true] {
                let mut h = harness();
                if !engine(&mut h) {
                    return;
                }
                copy_keys(&h);
                let then = if below { "\\r\\nbelow" } else { "\\rnew" };
                let b = open(
                    &mut h,
                    "rewrite",
                    &format!("stty -echo; seq 60; printf 'old word'; read l; printf '{then}'; read l"),
                );
                assert!(wait_screen(&mut h, b, "old word"));
                h.keys("M-m [");
                let set = [region_on(&text(&mut h, b), needle)];
                select(&mut h, b, &set);
                h.settle();
                assert!(text(&mut h, b).ends_with("old word\n"), "it is the last row");
                send(&mut h, b, "x\n");
                let printed = if below { "word\nbelow" } else { "new word\n" };
                assert!(wait(&mut h, |h| text(h, b).contains(printed)));
                h.keys("l");
                assert_eq!(
                    newest_kill(&mut h).as_deref(),
                    Some(copied),
                    "a row below: {below}"
                );
            }
        }
    }

    /// The last cell of each region is excluded.
    fn drawn_regions(h: &mut Harness, b: BufferId) -> Vec<((u16, u16), (u16, u16))> {
        let marks = h.update(|cx| overlay(cx.editor(), b).marks);
        marks.iter().map(|(cells, _)| (cells.start, cells.end)).collect()
    }

    #[test]
    fn a_region_that_starts_or_ends_in_blanks_before_a_wrap_copies_the_ones_selected() {
        // At five columns the line is `AB` with three blanks, and `CD`.
        let cases: [(&[(Pos, Pos)], &str); 8] = [
            (&[(3, 7)], "  CD"),
            (&[(7, 3)], "  CD"),
            (&[(0, 4)], "AB  "),
            (&[(0, 5)], "AB   "),
            (&[(2, 6)], "   C"),
            (&[(3, 4)], " "),
            (&[(2, 5)], "   "),
            (&[(2, 3), (4, 5)], " \n "),
        ];
        for (selected, copied) in cases {
            let mut h = harness();
            if !reflows_alone(&mut h) {
                return;
            }
            copy_keys(&h);
            let b = open(&mut h, "blanks", "echo 'AB   CD'; read x; exec sleep 60");
            assert!(wait_screen(&mut h, b, "CD"));
            h.keys("M-m [");
            let set: Vec<_> = selected.iter().map(|&(mark, head)| region(mark, head)).collect();
            select(&mut h, b, &set);
            h.settle();
            let term = shared(&mut h, b);
            h.update(|_| narrow(&term, 5));
            h.settle();
            read_all(&mut h, b);
            assert!(text(&mut h, b).starts_with("AB\nCD\n"));
            let cell = |pos: Pos| {
                let pos = u16::try_from(pos).expect("a column");
                (pos / 5, pos % 5)
            };
            let mut drawn = drawn_regions(&mut h, b);
            // The other cursors are drawn as a cell each.
            drawn.retain(|cells| {
                let cursor = |&(_, head): &(Pos, Pos)| cells.0 == cell(head);
                !selected[..selected.len() - 1].iter().any(cursor)
            });
            let wanted: Vec<_> = selected
                .iter()
                .map(|&(mark, head)| (cell(mark.min(head)), cell(mark.max(head))))
                .collect();
            assert_eq!(drawn, wanted, "the cells highlighted of {selected:?}");
            h.update(|_| narrow(&term, 80));
            h.settle();
            read_all(&mut h, b);
            assert_eq!(sels(&mut h, b).0, set, "{selected:?}");
            h.update(|_| narrow(&term, 5));
            h.settle();
            h.keys("l");
            assert_eq!(newest_kill(&mut h).as_deref(), Some(copied), "{selected:?}");
        }
    }

    #[test]
    fn unmarked_output_excludes_only_the_exit_notice_and_keeps_long_lines() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        let printed = "hello".repeat(60);
        let script = format!("echo 'Process exited with code 0'; echo '{printed}'");
        let b = open(&mut h, "unmarked", &script);
        assert!(wait(&mut h, |h| state(h, b) == Some(TermState::Exited)));
        let output = race(&mut h, move |core| async move {
            ned_term::api::capture_output(&core, b, &ned_base::CancelToken::detached())
                .await
                .expect("program output")
        });
        assert_eq!(output, format!("Process exited with code 0\n{printed}"));
    }

    fn sent_line(h: &mut Harness, b: BufferId, head: Pos) -> String {
        with_sels(h, b, |set| {
            set.assign(&[Selection::at(head)], 0, RegionState::Inactive, false);
        });
        race(h, move |core| async move {
            let view = core
                .read(|r| r.editor().view_showing(b))
                .expect("editor")
                .expect("view");
            let cancel = ned_base::CancelToken::detached();
            ned_term::copy::selection_text(&core, b, view, None, &cancel)
                .await
                .expect("current line")
        })
    }

    #[test]
    fn sending_at_the_final_line_break_does_not_repeat_the_last_command() {
        let mut h = harness();
        if !engine(&mut h) {
            return;
        }
        copy_keys(&h);
        let b = open(&mut h, "last", "stty -echo; seq 60; printf 'echo last'; read l");
        assert!(wait_screen(&mut h, b, "echo last"));
        h.keys("M-m [");
        let base = text(&mut h, b);
        assert!(base.ends_with("echo last\n"));
        assert_eq!(sent_line(&mut h, b, base.len()), "");
    }

    #[test]
    fn sending_keeps_a_wrapped_command_on_one_line_and_the_next_command_separate() {
        let mut h = harness();
        if !reflows_alone(&mut h) {
            return;
        }
        copy_keys(&h);
        let b = open(
            &mut h,
            "send",
            "echo 'echo hello'; echo next; echo other; read x; exec sleep 60",
        );
        assert!(wait_screen(&mut h, b, "other"));
        h.keys("M-m [");
        select(&mut h, b, &[region(16, 21), region(0, 15)]);
        h.settle();
        let term = shared(&mut h, b);
        h.update(|_| narrow(&term, 5));
        h.settle();
        read_all(&mut h, b);
        assert!(text(&mut h, b).starts_with("echo\nhello\nnext\n"));
        let (selections, primary, _) = sels(&mut h, b);
        let range = selections[primary].range().expect("primary region");
        let sent = race(&mut h, move |core| async move {
            let view = core
                .read(|r| r.editor().view_showing(b))
                .expect("editor")
                .expect("view");
            let cancel = ned_base::CancelToken::detached();
            let sent = ned_term::copy::selection_text(&core, b, view, Some(range.clone()), &cancel)
                .await
                .expect("selection");
            ned_term::copy::prepare_selection(&core, b, view, &cancel)
                .await
                .expect("prepare context");
            let context = core
                .read(|r| ned_term::copy::prepared_selection(r.editor(), b, range))
                .expect("editor")
                .expect("agent context");
            assert_eq!(context, sent);
            let seed = core
                .read(|r| ned_core::prompt::region_text(r.editor(), view))
                .expect("editor");
            assert_eq!(seed.as_deref(), Some(sent.as_str()));
            sent
        });
        assert_eq!(sent, "echo hello\nnext");
        assert!(newest_kill(&mut h).is_none());
        race(&mut h, move |core| async move {
            command(&core, b, "edit.copy_region")
        });
        h.settle();
        assert_eq!(newest_kill(&mut h).as_deref(), Some("echo hello\nnext\nother"));
        assert_eq!(state(&mut h, b), Some(TermState::Copy));
        assert!(!sels(&mut h, b).2);
        for head in [0, 5] {
            assert_eq!(sent_line(&mut h, b, head), "echo hello");
        }
    }

    #[test]
    fn generic_copy_and_yank_keep_empty_cursors_and_rectangle_padding() {
        for rectangle in [false, true] {
            let mut h = harness();
            if !engine(&mut h) {
                return;
            }
            copy_keys(&h);
            let main = h.update(|cx| {
                let ed = cx.editor();
                ed.focused_view(ed.focused_frame().expect("frame")).expect("main")
            });
            let b = open(&mut h, "rows", "printf 'one\\n\\nthree\\n'; read x");
            assert!(wait_screen(&mut h, b, "three"));
            h.keys("M-m [");
            read_all(&mut h, b);
            let first = at(&mut h, b, "one\n\nthree");
            let last = first + 5;
            if rectangle {
                select(&mut h, b, &[region(first, last + 3)]);
                with_sels(&mut h, b, |set| set.set_rect(true));
            } else {
                let blank = first + 4;
                select(
                    &mut h,
                    b,
                    &[
                        region(first, first + 3),
                        region(blank, blank),
                        region(last, last + 5),
                    ],
                );
            }
            race(&mut h, move |core| async move {
                command(&core, b, "edit.copy_region")
            });
            h.settle();
            let target = h.update(|cx| {
                let ed = cx.editor();
                let target = ed.create_buffer(
                    ned_core::buffer::BufferSpec::scratch("target")
                        .with_text(ned_text::Text::from(".\n.\n.")),
                );
                let view = ed.show_buffer(main, target);
                ned_core::view::ops::select(ed, view).expect("destination");
                let set = &mut ed.views.get_mut(view).expect("window").sels;
                *set = SelectionSet::new(0);
                if !rectangle {
                    set.add(Selection::at(2));
                    set.add(Selection::at(4));
                }
                target
            });
            race(
                &mut h,
                move |core| async move { command(&core, target, "edit.yank") },
            );
            h.settle();
            assert_eq!(
                text(&mut h, target),
                if rectangle {
                    "one.\n   .\nthr."
                } else {
                    "one.\n.\nthree."
                }
            );
        }
    }

    #[test]
    fn a_preview_cannot_send_a_different_windows_region() {
        let mut h = harness();
        if !reflows_alone(&mut h) {
            return;
        }
        copy_keys(&h);
        let mut spec = crate::common::spec(&h, "source", WORDS);
        spec.placement = manager::Placement::Window;
        let b = h.update(|cx| manager::spawn(cx, spec)).expect("source terminal");
        assert!(wait_screen(&mut h, b, "another line"));
        h.keys("M-m [");
        read_all(&mut h, b);
        let mut preview = crate::common::spec(&h, "preview", WORDS);
        preview.placement = manager::Placement::Hidden;
        let preview = h
            .update(|cx| manager::spawn(cx, preview))
            .expect("preview terminal");
        let (sender, other, range) = h.update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let sender = ed.view_showing(b).expect("sender");
            let other = ed.create_view(b, ned_core::view::ViewRole::Window, 0);
            let text = whole(ed, b);
            let selected = region_on(&text, "some selected words");
            set_regions(&mut ed.views[sender].sels, &[selected]);
            set_regions(&mut ed.views[other].sels, &[region_on(&text, "another line")]);
            ed.show_buffer(sender, preview);
            (sender, other, selected.range().expect("region"))
        });
        let sent = race(&mut h, move |core| async move {
            let cancel = ned_base::CancelToken::detached();
            ned_term::copy::prepare_selection(&core, b, other, &cancel)
                .await
                .expect("the other window owns the pins");
            ned_term::copy::selection_text(&core, b, sender, Some(range), &cancel).await
        });
        assert!(matches!(sent, Err(ned_core::CmdError::Cancelled)));
    }

    #[test]
    fn output_below_the_selection_during_extraction_keeps_the_same_cells() {
        let mut h = harness();
        if !reflows_alone(&mut h) {
            return;
        }
        let b = history(&mut h, "stream");
        let lines = (1000..3000).map(line).collect::<Vec<_>>().join("\n");
        let selected = region_on(&text(&mut h, b), &lines);
        select(&mut h, b, &[selected]);
        h.settle();
        let view = h.update(|cx| cx.editor().view_showing(b)).expect("view");
        let (release, resume) = tokio::sync::oneshot::channel();
        let (done, result) = tokio::sync::oneshot::channel();
        h.run("send during output", move |core| async move {
            let cancel = ned_base::CancelToken::detached();
            let budget = core.services().cpu.budget();
            let permits: Vec<_> =
                std::iter::from_fn(|| budget.try_acquire(ned_base::Prio::Interactive)).collect();
            let mut send = std::pin::pin!(ned_term::copy::selection_text(
                &core,
                b,
                view,
                selected.range(),
                &cancel
            ));
            assert!(futures_util::poll!(&mut send).is_pending());
            drop(permits);
            resume.await.expect("output reached the editor");
            let _ = done.send(send.await);
        });
        let term = shared(&mut h, b);
        let version = with_sels(&mut h, b, |set| set.version());
        send(&mut h, b, "more\n");
        assert!(printed(&mut h, &term, "got more"));
        assert!(wait(&mut h, |h| with_sels(h, b, |set| set.version()) != version));
        release.send(()).expect("resume the send");
        let sent = race(&mut h, move |_| async move { result.await.expect("send ended") });
        assert_eq!(sent.expect("unchanged pins"), lines);
    }

    #[test]
    fn a_wide_character_that_wraps_adds_no_blank_to_the_copy() {
        for copied in ["abcd", "abcd中ef", "d中"] {
            let mut h = harness();
            if !reflows_alone(&mut h) {
                return;
            }
            copy_keys(&h);
            let b = open(&mut h, "wide", "echo 'abcd中ef'; read x; exec sleep 60");
            assert!(wait_screen(&mut h, b, "ef"));
            h.keys("M-m [");
            let set = [region_on(&text(&mut h, b), copied)];
            select(&mut h, b, &set);
            h.settle();
            let term = shared(&mut h, b);
            // The character does not fit after `abcd`: the row's last cell stays empty.
            h.update(|_| narrow(&term, 5));
            h.settle();
            read_all(&mut h, b);
            assert!(text(&mut h, b).starts_with("abcd\n中ef\n"));
            h.keys("l");
            assert_eq!(newest_kill(&mut h).as_deref(), Some(copied));
        }
    }

    fn copied_during_a_build(
        h: &mut Harness,
        b: BufferId,
        meanwhile: impl FnOnce(&mut Cx<'_>, &Arc<TerminalShared>) + 'static,
    ) -> (Option<String>, String) {
        let (term, text_of) = (shared(h, b), materializer(h, b));
        let held = hold_builds(&text_of);
        race(h, move |core| async move {
            core.update(|_| narrow(&term, 40)).expect("the editor is free");
            command(&core, b, "terminal.copy_region");
            turns().await;
            core.update(|cx| meanwhile(cx, &term))
                .expect("the editor is free");
            turns().await;
            drop(held);
        });
        let line = line(4000);
        assert!(wait_within(h, LONG, |h| !text(h, b).contains(&line)));
        h.settle();
        (newest_kill(h), h.echo().unwrap_or_default())
    }

    #[test]
    fn a_copy_waits_for_the_rows_and_takes_what_was_selected_or_nothing() {
        let copied = (2000..2003).map(line).collect::<Vec<_>>().join("\n");
        let nothing = "Nothing was copied";
        let with_region = |name: &str| {
            let mut h = harness();
            reflows_alone(&mut h).then(|| {
                let b = history(&mut h, name);
                let set = [region_on(&text(&mut h, b), &copied)];
                select(&mut h, b, &set);
                h.settle();
                (h, b)
            })
        };
        let Some((mut h, b)) = with_region("resized") else {
            return;
        };
        let (kill, _) = copied_during_a_build(&mut h, b, |_, term| narrow(term, 30));
        assert_eq!(kill.as_deref(), Some(copied.as_str()), "another width meanwhile");

        let (mut h, b) = with_region("written").expect("the engine");
        let (kill, echo) = copied_during_a_build(&mut h, b, move |cx, _| {
            let set = [region_on(&whole(cx.editor(), b), "05000 the quick")];
            set_regions(sels_of(cx.editor(), b), &set);
        });
        assert_eq!(kill, None, "a script selected something else");
        assert!(echo.contains(nothing), "{echo:?}");

        let (mut h, b) = with_region("interrupted").expect("the engine");
        let (kill, _) = copied_during_a_build(&mut h, b, |cx, _| {
            cx.services().interrupt.quit.bump();
        });
        assert_eq!(kill, None, "interrupting the read leaves the clipboard alone");
        assert_eq!(state(&mut h, b), Some(TermState::Copy));

        let (mut h, b) = with_region("pruned").expect("the engine");
        let (kill, echo) = copied_during_a_build(&mut h, b, |_, term| {
            term.with_backend(|vt| {
                vt.set_scrollback_bytes(0).expect("no scrollback");
                vt.feed("more\r\n".repeat(2000).as_bytes(), &mut Effects::default());
            });
        });
        assert_eq!(kill, None, "the rows are gone");
        assert!(echo.contains(nothing), "{echo:?}");
    }

    /// Runs the next of `steps` just before each change of a terminal's text.
    struct Steps {
        inner: Rc<dyn ExternalApplyHook>,
        steps: RefCell<VecDeque<Box<dyn FnOnce()>>>,
    }

    impl ExternalApplyHook for Steps {
        fn before(&self, cx: &mut Cx<'_>, b: BufferId) {
            self.inner.before(cx, b);
            let step = self.steps.borrow_mut().pop_front();
            if let Some(step) = step {
                step();
            }
        }

        fn after(&self, cx: &mut Cx<'_>, b: BufferId) {
            self.inner.after(cx, b);
        }
    }

    fn copied_while_pruned(h: &mut Harness, rows: Range<usize>) -> (usize, Option<String>, String) {
        let name = format!("prune{}", rows.start);
        let b = open(
            h,
            &name,
            "seq -f 'row %04g' 1 4000; printf 'the last words'; read x",
        );
        assert!(wait_screen(h, b, "the last words"));
        h.keys("M-m [");
        read_all(h, b);
        let set = {
            let text = text(h, b);
            let row = |n: usize| text.find(&format!("row {:04}", n + 1)).expect("the row");
            region(row(rows.start), row(rows.end))
        };
        select(h, b, &[set]);
        h.settle();
        let term = shared(h, b);
        let pruned = Rc::new(Cell::new(0));
        let count = Rc::clone(&pruned);
        race(h, move |core| async move {
            core.update(|cx| {
                five_reflows(&term);
                let ed = cx.editor();
                let inner = ed.reg.hooks.external_apply.clone().expect("copy mode's hook");
                // Reflow during the full rebuild, then prune before the copy refreshes the carried text.
                let reflowed = Arc::clone(&term);
                let reflow = move || narrow(&reflowed, 40);
                let prune = move || {
                    let total = || term.with_backend(|vt| vt.scrollbar().total);
                    let before = total();
                    term.with_backend(|vt| {
                        vt.set_scrollback_bytes(1).expect("the least scrollback");
                        vt.feed(b"\r\n", &mut Effects::default());
                    });
                    count.set(usize::try_from(before + 1 - total()).expect("rows"));
                };
                let steps: [Box<dyn FnOnce()>; 2] = [Box::new(reflow), Box::new(prune)];
                let hook = Steps {
                    inner,
                    steps: RefCell::new(steps.into()),
                };
                let unit = ed.units.open("prune");
                Registrar::new(ed, unit, OwnerClass::User).external_apply(Rc::new(hook));
            })
            .expect("the editor is free");
            command(&core, b, "terminal.copy_region");
            turns().await;
        });
        (pruned.get(), newest_kill(h), h.echo().unwrap_or_default())
    }

    #[test]
    fn a_copy_whose_start_is_pruned_while_the_core_reads_its_rows_copies_nothing() {
        let mut h = harness();
        if !reflows_alone(&mut h) {
            return;
        }
        copy_keys(&h);
        // The engine prunes whole pages of its own: the first copy, of rows that stay, tells how many rows.
        let (pruned, kill, echo) = copied_while_pruned(&mut h, 3900..3902);
        assert!((20..3800).contains(&pruned), "{pruned} rows went");
        assert_eq!(kill.as_deref(), Some("row 3901\nrow 3902\n"), "{echo:?}");
        let mut h = harness();
        copy_keys(&h);
        let (again, kill, echo) = copied_while_pruned(&mut h, pruned - 10..pruned + 10);
        assert_eq!(again, pruned);
        assert_eq!(kill, None);
        assert!(echo.contains("Nothing was copied"), "{echo:?}");
    }

    /// More reflows than are recorded: a text or a cell from before them has no place any more.
    fn five_reflows(term: &Arc<TerminalShared>) {
        for cols in [41, 42, 43, 44, 45] {
            narrow(term, cols);
        }
    }

    #[test]
    fn a_region_replaced_in_a_text_older_than_the_recorded_reflows_is_not_the_old_one() {
        for added in [false, true] {
            let mut h = harness();
            if !reflows_alone(&mut h) {
                return;
            }
            let b = history(&mut h, "evicted");
            let set = [region_on(&text(&mut h, b), "02000 the quick")];
            select(&mut h, b, &set);
            h.settle();
            let (kill, echo) = copied_during_a_build(&mut h, b, move |cx, term| {
                five_reflows(term);
                let text = whole(cx.editor(), b);
                let [old, new] =
                    ["02000 the quick", "05000 the quick"].map(|needle| region_on(&text, needle));
                let set: &[_] = if added { &[old, new] } else { &[new] };
                set_regions(sels_of(cx.editor(), b), set);
            });
            assert_eq!(kill, None, "a second one: {added}");
            assert!(echo.contains("Nothing was copied"), "{echo:?}");
            assert_eq!(clipboard(&mut h), None);
            assert_eq!(
                (sels(&mut h, b).2, state(&mut h, b)),
                (false, Some(TermState::Copy))
            );
            read_all(&mut h, b);
            let set = [region_on(&text(&mut h, b), "05000 the quick")];
            select(&mut h, b, &set);
            h.settle();
            h.keys("l");
            assert_eq!(newest_kill(&mut h).as_deref(), Some("05000 the quick"));
        }
    }

    fn pointer(h: &Harness, kind: PointerKind, row: u16, col: u16) -> UiMsg {
        let frame = &h.snapshot().frames[0];
        let view = frame
            .views
            .iter()
            .find(|v| matches!(v.content, ViewContent::Terminal(_)))
            .expect("a terminal window");
        let header = view
            .header
            .as_ref()
            .map_or(0.0, |header| f32::from(header.height));
        let x = view.geom.rect.x as f32
            + view.geom.text_x() as f32
            + (f32::from(col) + 0.5) * view.geom.grid().px();
        let y = view.geom.rect.y as f32 + header + (f32::from(row) + 0.5) * f32::from(view.geom.cell_h);
        UiMsg::Input(InputEvent::Pointer {
            seq: InputSeq::default(),
            frame: frame.id,
            kind,
            hit: Some(hit_test(frame, x, y).expect("a hit")),
            pos: (x, y),
            mods: Mods::empty(),
        })
    }

    const PRESS: PointerKind = PointerKind::Press {
        button: MouseButton::Left,
        clicks: 1,
    };

    const RELEASE: PointerKind = PointerKind::Release {
        button: MouseButton::Left,
    };

    #[test]
    fn a_drag_whose_start_is_lost_copies_nothing() {
        for (from_char, released_outside) in [(false, false), (true, false), (false, true)] {
            let mut h = harness();
            if !reflows_alone(&mut h) {
                return;
            }
            let b = words(&mut h, "lost");
            if from_char {
                h.keys("ESC");
                assert_eq!(state(&mut h, b), Some(TermState::Char));
            }
            let row = |h: &mut Harness, needle: &str| {
                let text = text(h, b);
                let line = text.lines().position(|l| l.contains(needle)).expect("the line");
                u16::try_from(line).expect("a row")
            };
            let at = row(&mut h, "some selected");
            for (kind, col) in [(PRESS, 5), (PointerKind::Move, 13)] {
                let event = pointer(&h, kind, at, col);
                h.send(event);
            }
            assert_eq!(regions(&mut h, b), ["selected"]);
            let term = shared(&mut h, b);
            for cols in [41, 42, 43, 44, 45] {
                h.update(|_| narrow(&term, cols));
                h.settle();
            }
            read_all(&mut h, b);
            assert_eq!(regions(&mut h, b), ["selected"], "it stays on its text");
            let at = row(&mut h, "another line");
            let moved = pointer(&h, PointerKind::Move, at, 7);
            h.send(moved);
            let mut release = pointer(&h, RELEASE, at, 7);
            if released_outside && let UiMsg::Input(InputEvent::Pointer { hit, .. }) = &mut release {
                *hit = None;
            }
            h.send(release);
            h.settle();
            let what = format!("from char {from_char}, released outside {released_outside}");
            assert_eq!(newest_kill(&mut h), None, "{what}");
            assert_eq!(clipboard(&mut h), None, "{what}");
            let echo = h.echo().unwrap_or_default();
            assert!(echo.contains("Nothing was copied"), "{what}: {echo:?}");
            let after = if from_char {
                TermState::Char
            } else {
                TermState::Copy
            };
            assert_eq!(state(&mut h, b), Some(after), "{what}");
        }
    }

    #[test]
    fn a_region_waits_on_its_own_screen_while_the_other_one_is_resized() {
        let mut h = harness();
        if !reflows_alone(&mut h) {
            return;
        }
        copy_keys(&h);
        let b = open(
            &mut h,
            "screens",
            "stty -echo; for n in 1 2; do printf 'w%.0s' $(seq 70); echo; done; echo 'some selected words'; \
             read l; printf '\\033[?1049hfull screen'; read l; printf '\\033[?1049lback'; read l",
        );
        assert!(wait_screen(&mut h, b, "some selected"));
        h.keys("M-m [");
        read_all(&mut h, b);
        // The selection reaches the blank row that the program will overwrite on return.
        let set = [region_on(&text(&mut h, b), "selected words\n\n")];
        select(&mut h, b, &set);
        h.settle();
        send(&mut h, b, "x\n");
        assert!(wait(&mut h, |h| text(h, b).contains("full screen")));
        let term = shared(&mut h, b);
        h.update(|_| narrow(&term, 40));
        h.settle();
        send(&mut h, b, "x\n");
        assert!(wait(&mut h, |h| text(h, b).contains("some selected words\nback")));
        h.keys("l");
        assert_eq!(newest_kill(&mut h).as_deref(), Some("selected words\nback\n"));
    }

    #[test]
    fn another_windows_selections_are_taken_on_their_own_cells() {
        let mut h = harness();
        if !reflows_alone(&mut h) {
            return;
        }
        copy_keys(&h);
        let mut spec = crate::common::spec(&h, "windows", WORDS);
        spec.placement = manager::Placement::Window;
        let b = h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
        assert!(wait_screen(&mut h, b, "another line"));
        h.keys("M-m [");
        read_all(&mut h, b);
        let set = [region_on(&text(&mut h, b), "some")];
        select(&mut h, b, &set);
        h.settle();
        let term = shared(&mut h, b);
        let before = term.size().cols;
        h.keys("C-x 3");
        assert!(
            wait(&mut h, |_| term.size().cols < before),
            "the split narrowed the terminal"
        );
        h.settle();
        // The window copy mode does not follow has its own selections, written before the reflow.
        let other = h.update(|cx| {
            let ed = cx.editor();
            let focused = ed
                .focused_frame()
                .and_then(|f| ed.focused_view(f))
                .expect("a window");
            let at = whole(ed, b).find("line of words").expect("the words");
            let (other, view) = ed
                .views
                .iter_mut()
                .find(|(id, v)| v.buffer == b && *id != focused)
                .expect("the other window");
            view.sels.set(0, Selection::at(at));
            view.sels.set_region(RegionState::Inactive);
            narrow(&term, 31);
            other
        });
        h.settle();
        let at_point = |ed: &mut Editor| {
            ed.flush(b);
            whole(ed, b)[ed.views[other].sels.primary().head..].to_owned()
        };
        let shown = h.update(|cx| {
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("a frame");
            ned_core::view::ops::select(ed, other).expect("the window takes the focus");
            assert_eq!(ed.focused_view(frame), Some(other));
            at_point(ed)
        });
        assert!(
            shown.starts_with("line of words"),
            "carried with the text: {shown:?}"
        );
        h.keys("i");
        let shown = h.update(|cx| at_point(cx.editor()));
        assert!(
            shown.starts_with("ine of words"),
            "a motion goes on from there: {shown:?}"
        );
    }
}
