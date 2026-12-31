// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

mod view {
    use std::sync::Arc;

    use ned_base::{BufferId, InputSeq, Version, ViewId};
    use ned_core::buffer::{BufferKind, BufferProps, BufferSpec, Role, Visibility};
    use ned_core::cx::Cx;
    use ned_core::editor::Editor;
    use ned_core::registry::{OwnerClass, Registrar};
    use ned_core::view::display_rule::{
        self, BufferMatch, DisplayAction, DisplayParams, DisplayRule, NamedMatch, show_side,
    };
    use ned_core::view::ops;
    use ned_core::view::{Axis, history, tab};
    use ned_display::{Hit, HitArea, HitTarget, InputEvent, Mods, MouseButton, PointerKind};
    use ned_text::Text;

    use super::common::{TestCore, frame, selected, update};

    fn buffer(cx: &mut Cx<'_>, name: &str, lines: usize) -> BufferId {
        let text: String = (0..lines).map(|i| format!("line {i}\n")).collect();
        let listed = BufferProps {
            visibility: Some(Visibility::Listed),
            ..BufferProps::new(Role::Tool, "list")
        };
        cx.editor().create_buffer(
            BufferSpec::new(name, BufferKind::Special)
                .with_props(listed)
                .with_text(Text::from(text.as_str())),
        )
    }

    /// Display rules only need the major mode ID, so skip activation hooks.
    fn in_mode(cx: &mut Cx<'_>, buffer: BufferId, mode: &str) {
        let ed = cx.editor();
        let mode = ned_core::mode::named(ed, mode).expect("the mode exists");
        ed.buffers.get_mut(buffer).expect("the buffer").major = mode;
    }

    fn side(ed: &Editor) -> Option<ViewId> {
        ed.frames[frame(ed)].tab().and_then(|t| t.side).map(|s| s.view)
    }

    fn windows(ed: &Editor) -> Vec<ViewId> {
        ed.frames[frame(ed)]
            .tab()
            .map(|t| t.windows())
            .unwrap_or_default()
    }

    #[test]
    fn display_rules_come_before_the_callers_action_users_first_newest_first() {
        let t = TestCore::new();
        update(&t, |cx| {
            let (help, log, plain) = (
                buffer(cx, "help", 2),
                buffer(cx, "log", 2),
                buffer(cx, "plain", 2),
            );
            in_mode(cx, help, "help-page");
            let ed = cx.editor();
            ed.buffers.get_mut(log).expect("the log").props.kind = Arc::from("log");
            let unit = ed.units.open("rules");
            let mut base = Registrar::new(ed, unit, OwnerClass::Base);
            let popup = |when| (when, DisplayAction::BottomPopup, DisplayParams::POPUP);
            for (when, action, params) in [
                popup(NamedMatch::Mode(Arc::from("help-page"))),
                popup(NamedMatch::Kind(Arc::from("log"))),
            ] {
                display_rule::add_named_rule(&mut base, when, action, params);
            }
            let mut user = Registrar::new(ed, unit, OwnerClass::User);
            let right = DisplayRule {
                when: BufferMatch::Kind(Arc::from("log")),
                action: DisplayAction::Right,
                params: DisplayParams::PLAIN,
            };
            display_rule::add_rule(&mut user, right);
            ed.buffers.rename(log, "renamed");
            let rules = display_rule::rules(ed);
            assert_eq!(rules[0].action, DisplayAction::Right, "the user's rule first");
            assert_eq!(
                rules[1].when,
                NamedMatch::Kind(Arc::from("log")),
                "then the newest base rule"
            );
            assert_eq!(
                display_rule::matching(ed, help).map(|(a, _)| a),
                Some(DisplayAction::BottomPopup)
            );
            assert_eq!(
                display_rule::matching(ed, log).map(|(a, _)| a),
                Some(DisplayAction::Right),
                "by its kind, whatever its title"
            );
            assert_eq!(display_rule::matching(ed, plain), None);
            let shown = display_rule::display_buffer(cx, help, DisplayAction::Same, DisplayParams::PLAIN);
            assert_eq!(shown, side(cx.editor()), "the rule's action, not the caller's");
        });
    }

    #[test]
    fn a_hidden_slot_gives_keys_to_a_visible_window_before_redisplay() {
        let t = TestCore::new();
        update(&t, |cx| {
            let f = frame(cx.editor());
            let upper = selected(cx.editor());
            let lower = ops::split(cx, upper, Axis::Vertical, true, Some(2)).expect("split");
            ops::select(cx.editor(), lower).expect("lower window");
            let draft = buffer(cx, "draft", 4);
            let params = DisplayParams {
                no_other_window: false,
                ..DisplayParams::POPUP
            };
            let popup = show_side(cx, draft, params).expect("popup");
            assert_eq!(cx.editor().focused_view(f), Some(popup));

            assert!(ops::is_shown(cx.editor(), lower), "visible but unselected");
            assert!(ops::is_shown(cx.editor(), popup));
            // Three rows leave just one for the two stacked windows.
            let metrics = Arc::new(ned_display::MetricsTable::fixed(8, 160, 120));
            ned_core::view::frame::set_metrics(cx, Some(f), metrics.clone());
            let ed = cx.editor();
            assert!(ops::cells_of(ed, popup, &metrics).is_none());
            assert_eq!(ops::cells_of(ed, lower, &metrics).expect("lower").rows, 0);
            assert!(ops::is_shown(ed, upper));
            assert!(!ops::is_shown(ed, lower));
            assert!(!ops::is_shown(ed, popup));
            assert_eq!(ed.focused_view(f), Some(upper));
            assert_eq!(ops::other(ed, f, -1), Some(upper), "cycling to the hidden slot");
            assert_eq!(ed.focused_view(f), Some(upper));
        });
    }

    #[test]
    fn closing_a_window_in_another_tab_is_undoable_there() {
        update(&TestCore::new(), |cx| {
            let first = selected(cx.editor());
            ops::split(cx, first, Axis::Vertical, true, None).expect("split");
            let ed = cx.editor();
            let f = frame(ed);
            let b = ed.views[first].buffer;
            tab::history_back(ed, f).expect("undo split");
            tab::history_forward(ed, f).expect("redo split");
            let second = windows(ed)[1];
            tab::new_tab(ed, f, None, b).expect("new tab");
            ops::delete(ed, second).expect("close saved window");
            tab::select_tab(ed, f, 0).expect("first tab");
            tab::history_back(ed, f).expect("undo deletion");
            assert_eq!(windows(ed).len(), 2);
        });
    }

    #[test]
    fn live_layouts_follow_the_selected_text_and_sessions_drop_the_mark() {
        use ned_core::view::config::{WindowConfig, restore_current};
        use ned_text::{RegionState, Selection};

        for (head, mark) in [(17, 12), (12, 17)] {
            for at in [0, 12, 17] {
                update(&TestCore::new(), |cx| {
                    let ed = cx.editor();
                    let view = selected(ed);
                    let f = frame(ed);
                    let b = ed.create_buffer(
                        BufferSpec::new("people.txt", BufferKind::File)
                            .with_text(Text::from("Carol\nDavid\nFrank\n")),
                    );
                    ed.buffers.get_mut(b).expect("file").file = Some(ned_core::files::FileBinding {
                        path: "people.txt".into(),
                        ..Default::default()
                    });
                    ops::show(ed, view, b).expect("file window");
                    ed.views[view].sels.set(
                        0,
                        Selection {
                            head,
                            mark: Some(mark),
                            goal: None,
                        },
                    );
                    ed.views[view].sels.set_region(RegionState::Active);
                    let saved = WindowConfig::of_tab(ed, ed.frames[f].tab().expect("tab"));
                    let bytes = serde_json::to_vec(&saved).expect("session");
                    cx.edit(b)
                        .expect("editable")
                        .insert(at, "Alice\n")
                        .expect("insert");
                    ned_core::edit::commit::commit_buffer(cx, b);
                    let ed = cx.editor();
                    assert!(restore_current(ed, f, &saved));
                    let sels = &ed.views[selected(ed)].sels;
                    let shift = if at == 17 { 0 } else { 6 };
                    assert_eq!(sels.primary().head, head + shift);
                    assert_eq!(sels.primary().mark, Some(mark + shift));
                    assert!(sels.region.is_active());
                    cx.edit(b)
                        .expect("editable")
                        .replace(12 + shift..17 + shift, "Eve")
                        .expect("replace");
                    ned_core::edit::commit::commit_buffer(cx, b);
                    let ed = cx.editor();
                    assert!(restore_current(ed, f, &saved));
                    let sels = &ed.views[selected(ed)].sels;
                    assert_eq!(sels.primary().mark, None);
                    assert!(!sels.region.is_active());

                    let session = serde_json::from_slice(&bytes).expect("session");
                    assert!(restore_current(ed, f, &session));
                    let sels = &ed.views[selected(ed)].sels;
                    assert_eq!(sels.primary().mark, None);
                    assert!(!sels.region.is_active());
                });
            }
        }
    }

    #[test]
    fn scrolling_past_a_finished_selection_keeps_both_ends() {
        update(&TestCore::new(), |cx| {
            let b = buffer(cx, "lines", 100);
            let ed = cx.editor();
            let view = selected(ed);
            ops::show(ed, view, b).expect("lines");
            let region = ned_text::Selection {
                head: 6,
                mark: Some(0),
                goal: None,
            };
            ed.views[view].sels.set(0, region);
            ed.views[view].sels.set_region(ned_text::RegionState::Active);
            for rows in [40, -40] {
                ned_core::view::pointer::scroll(ed, view, rows);
                assert_eq!(*ed.views[view].sels.primary(), region);
            }
        });
    }

    #[test]
    fn a_walk_back_finds_point_on_its_text_after_edits_of_the_hidden_buffer() {
        update(&TestCore::new(), |cx| {
            let view = selected(cx.editor());
            let (a, b) = (buffer(cx, "left", 5), buffer(cx, "right", 5));
            ops::show(cx.editor(), view, a).expect("left");
            cx.editor().views[view].sels.set(0, ned_text::Selection::at(3));
            ops::show(cx.editor(), view, b).expect("right");
            let insert = |cx: &mut Cx<'_>| {
                cx.edit(a)
                    .expect("writable")
                    .replace(0..0, "1234")
                    .expect("insert");
            };
            insert(cx);
            let ed = cx.editor();
            assert_eq!(history::back(ed, view), Ok(a));
            assert_eq!(ed.views[view].sels.primary().head, 7);
            assert_eq!(history::forward(ed, view), Ok(b));

            let other = ops::split(cx, view, Axis::Vertical, true, None).expect("a split");
            let ed = cx.editor();
            ops::show(ed, other, a).expect("left");
            ed.views[other].sels.set(0, ned_text::Selection::at(1));
            ops::show(ed, other, b).expect("right");
            insert(cx);
            let ed = cx.editor();
            assert_eq!(history::back(ed, view), Ok(a));
            assert_eq!(ed.views[view].sels.primary().head, 11, "not the other window's");
        });
    }

    fn end_batch(cx: &mut Cx<'_>) {
        for step in cx.editor().reg.hooks.background.clone() {
            (step.step)(cx);
        }
    }

    #[test]
    fn killing_the_last_listed_buffer_leaves_a_window_on_a_new_scratch() {
        let t = TestCore::new();
        let unlisted = update(&t, |cx| {
            let ed = cx.editor();
            let main = selected(ed);
            let messages = ed.buffers.by_name("Messages").expect("the log");
            ed.buffers.get_mut(messages).expect("the log").props.role = Role::Internal;
            let scratch = ed.views[main].buffer;
            ops::buffer_killed(ed, scratch);
            ed.kill_buffer(scratch);
            let shown = ed.views.get(main).map(|v| v.buffer).expect("the window stays");
            assert_ne!(shown, scratch);
            assert_eq!(
                ed.buffers.get(shown).map(|b| b.kind),
                Some(BufferKind::Scratch),
                "a new scratch"
            );
            // The window model replaces a tab's missing last view at the end of the batch.
            ed.buffers.get_mut(shown).expect("the new scratch").props.role = Role::Internal;
            ed.views.remove(main);
            shown
        });
        update(&t, |cx| {
            end_batch(cx);
            let ed = cx.editor();
            let windows = windows(ed);
            assert_eq!(windows.len(), 1);
            let buffer = ed.views.get(windows[0]).map(|v| v.buffer).expect("a live window");
            assert_ne!(buffer, unlisted);
            assert_eq!(ed.buffers.get(buffer).map(|b| b.kind), Some(BufferKind::Scratch));
            assert_eq!(selected(ed), windows[0]);
            let f = frame(ed);
            assert_eq!(
                tab::new_tab(ed, f, None, BufferId::default()),
                Err(tab::TabError::NoTab),
                "no tab on a dead buffer"
            );
        });
    }

    #[test]
    fn a_drag_keeps_its_mark_in_a_text_that_shrank() {
        let t = TestCore::new();
        update(&t, |cx| {
            let ed = cx.editor();
            let window = selected(ed);
            let f = frame(ed);
            let scratch = ed.views[window].buffer;
            cx.edit(scratch)
                .expect("a transaction")
                .insert(0, "hello world, a long line of text")
                .expect("inserted");
            cx.editor().flush(scratch);
            let sink = cx
                .editor()
                .reg
                .hooks
                .dispatch
                .pointer
                .clone()
                .expect("the window model's sink");
            let hit = |p| Hit {
                view: Some(window),
                float: None,
                area: HitArea::Body,
                row: 0,
                target: HitTarget::Pos(p),
                buffer: None,
                version: Version::ZERO,
                inline: false,
                void: false,
            };
            let press = InputEvent::Pointer {
                seq: InputSeq(1),
                frame: f,
                kind: PointerKind::Press {
                    button: MouseButton::Left,
                    clicks: 1,
                },
                hit: Some(hit(25)),
                pos: (10.0, 10.0),
                mods: Mods::empty(),
            };
            sink.pointer(cx, &press);
            let len = cx.editor().buffers.get(scratch).expect("scratch").text().len();
            cx.edit(scratch)
                .expect("a transaction")
                .replace(0..len, "hi")
                .expect("replaced");
            cx.editor().flush(scratch);
            let moved = InputEvent::Pointer {
                seq: InputSeq(2),
                frame: f,
                kind: PointerKind::Move,
                hit: Some(hit(1)),
                pos: (12.0, 10.0),
                mods: Mods::empty(),
            };
            sink.pointer(cx, &moved);
            let ed = cx.editor();
            let mark = ed.views[window].sels.primary().mark.expect("a mark");
            assert!(
                mark <= ed.buffers.get(scratch).expect("scratch").text().len(),
                "{mark}"
            );
        });
    }

    #[test]
    fn a_closed_window_takes_its_decorations_from_every_buffer_it_showed() {
        use ned_base::NamespaceId;
        use ned_text::{DecorFilter, DecorKind, DecorScope, Decoration, Gravity};

        let t = TestCore::new();
        update(&t, |cx| {
            let main = selected(cx.editor());
            let (a, b) = (buffer(cx, "a", 3), buffer(cx, "b", 3));
            ops::show(cx.editor(), main, a).expect("a window");
            let other = ops::split(cx, main, Axis::Vertical, true, None).expect("room to split");
            let ed = cx.editor();
            let ghost = Decoration {
                range: 0..0,
                kind: DecorKind::Eol {
                    text: ned_text::StyledText::plain("ghost", None),
                    style: ned_text::EolStyle::Trailing { gap: 1 },
                },
                priority: 0,
                scope: DecorScope::View(other),
                gravity: (Gravity::Left, Gravity::Right),
                evaporate: false,
                data: None,
            };
            ed.buffers
                .get_mut(a)
                .expect("a")
                .derived()
                .decor
                .add(NamespaceId(0), ghost);
            ops::show(ed, other, b).expect("the window shows b");
            let filter = DecorFilter {
                view: Some(other),
                ..DecorFilter::default()
            };
            let count = |ed: &Editor| {
                ed.buffers
                    .get(a)
                    .expect("a")
                    .decor()
                    .query(0..10, &filter)
                    .count()
            };
            assert_eq!(count(ed), 1, "the window still holds it while it lives");
            ops::delete(ed, other).expect("the window closes");
            let left = count(ed);
            assert_eq!(
                left, 0,
                "the view-scoped decoration of a buffer it no longer showed went too"
            );
        });
    }
}
