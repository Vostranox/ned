// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::{BufferId, FrameId, ViewId};

use super::*;
use crate::buffer::{BufferKind, BufferSpec};
use crate::server::tests::TestCore;
use crate::server::{Frontend, open_new_frame};
use crate::view::history;
use crate::view::ops;
use crate::view::window::Axis;

fn first(t: &TestCore) -> FrameId {
    t.read(|ed| ed.frames.keys().next().expect("the startup frame"))
}

fn buffer(t: &TestCore, name: &str) -> BufferId {
    t.update(|cx| {
        cx.editor()
            .create_buffer(BufferSpec::new(name, BufferKind::Special))
    })
}

fn selected(t: &TestCore, frame: FrameId) -> ViewId {
    t.read(|ed| ops::selected(ed, frame).expect("a window"))
}

fn shows(t: &TestCore, frame: FrameId) -> (Vec<String>, usize) {
    t.read(|ed| {
        let f = &ed.frames[frame];
        let names = f
            .tab()
            .expect("a tab")
            .root
            .views()
            .iter()
            .map(|v| {
                ed.buffers
                    .get(ed.views[*v].buffer)
                    .expect("alive")
                    .name()
                    .to_string()
            })
            .collect();
        (names, f.tabs.len())
    })
}

fn after_command(t: &TestCore) {
    t.update(|cx| after_change(cx, &[]).expect("the watch runs"));
}

fn visit(t: &TestCore, view: ViewId, b: BufferId) {
    t.update(|cx| {
        let ed = cx.editor();
        history::record(ed, view);
        ed.show_buffer(view, b);
    });
    after_command(t);
}

fn split_showing(t: &TestCore, frame: FrameId, b: BufferId) -> ViewId {
    let view = selected(t, frame);
    t.update(|cx| ops::split_showing(cx, view, Axis::Horizontal, true, None, b).expect("room to split"))
}

#[test]
fn two_frames_share_a_space_and_it_keeps_the_layout_of_the_frame_that_left_it_last() {
    let t = TestCore::new();
    let one = first(&t);
    let notes = buffer(&t, "notes");
    split_showing(&t, one, notes);
    after_command(&t);
    let two = t
        .update(|cx| open_new_frame(cx, Frontend::Gui, None))
        .expect("a display");
    after_command(&t);
    assert_eq!(
        t.read(|ed| space_of(ed, two)),
        SpaceId(0),
        "a new frame shows its frame's space"
    );
    assert_eq!(t.read(|ed| frames_showing(ed, SpaceId(0))), vec![one, two]);

    let work = t.update(|cx| create(cx.editor(), "work")).expect("a new space");
    let main_tab = t.read(|ed| ed.frames[one].tabs[0].id);
    t.update(|cx| switch(cx.editor(), two, work))
        .expect("two leaves main");
    assert_eq!(
        shows(&t, one).0,
        vec!["scratch".to_owned(), "notes".to_owned()],
        "one keeps its windows"
    );

    t.update(|cx| switch(cx.editor(), one, work))
        .expect("one goes to work too");
    t.read(|ed| assert_ne!(ed.frames[one].tabs[0].id, ed.frames[two].tabs[0].id));
    assert_eq!(
        shows(&t, one).0,
        vec!["scratch".to_owned()],
        "a copy of what two shows there"
    );
    t.update(|cx| switch(cx.editor(), two, SpaceId(0)))
        .expect("two back to main");
    assert_eq!(t.read(|ed| main_tab.index(ed, two)), Ok(0));
    assert_eq!(
        shows(&t, two).0,
        vec!["scratch".to_owned(), "notes".to_owned()],
        "main keeps the layout of one, which left it last"
    );
}

#[test]
fn killing_a_space_keeps_its_buffers_and_moves_its_frames() {
    let t = TestCore::new();
    let frame = first(&t);
    assert_eq!(
        t.update(|cx| kill(cx.editor(), SpaceId(0))),
        Err(SpaceError::Sole)
    );
    let work = t.update(|cx| create(cx.editor(), "work")).expect("a new space");
    t.update(|cx| switch(cx.editor(), frame, work)).expect("switched");
    let notes = buffer(&t, "notes");
    split_showing(&t, frame, notes);
    after_command(&t);
    let views = t.read(|ed| ed.frames[frame].tab().expect("a tab").root.views());
    t.update(|cx| kill(cx.editor(), work)).expect("killed");
    assert_eq!(t.read(|ed| space_of(ed, frame)), SpaceId(0));
    assert_eq!(t.read(ids), vec![SpaceId(0)]);
    assert!(t.read(|ed| ed.buffers.get(notes).is_some()), "its buffers stay");
    assert!(
        t.read(|ed| holds(ed, SpaceId(0), notes)),
        "the next space lists them"
    );
    assert!(
        t.read(|ed| views.iter().all(|v| !ed.views.contains_key(*v))),
        "its windows close"
    );
}

#[test]
fn a_window_shows_its_own_buffer_after_a_rename_while_its_space_was_away() {
    let t = TestCore::new();
    let frame = first(&t);
    let shell = buffer(&t, "shell");
    let second = buffer(&t, "shell");
    assert_eq!(
        t.read(|ed| ed.buffers.get(second).map(|b| b.name().to_string())),
        Some("shell<2>".to_owned())
    );
    let window = split_showing(&t, frame, second);
    let work = t.update(|cx| create(cx.editor(), "work")).expect("a new space");
    t.update(|cx| switch(cx.editor(), frame, work)).expect("switched");
    // The second shell takes the first one's name, freeing `shell<2>` for a new buffer.
    t.update(|cx| {
        let ed = cx.editor();
        ed.kill_buffer(shell);
        ed.buffers.rename(second, "shell");
    });
    let newer = buffer(&t, "shell");
    assert_eq!(
        t.read(|ed| ed.buffers.get(newer).map(|b| b.name().to_string())),
        Some("shell<2>".to_owned())
    );
    t.update(|cx| switch(cx.editor(), frame, SpaceId(0)))
        .expect("back");
    assert_eq!(
        t.read(|ed| ed.views.get(window).map(|v| v.buffer)),
        Some(second),
        "the window shows the buffer it showed, by its new name"
    );
}

#[test]
fn a_buffer_made_without_its_event_joins_the_space_it_was_made_in_once() {
    let t = TestCore::new();
    let frame = first(&t);
    let work = t.update(|cx| create(cx.editor(), "work")).expect("a new space");
    t.update(|cx| switch(cx.editor(), frame, work)).expect("switched");
    let hidden = buffer(&t, "hidden");
    after_command(&t);
    assert!(
        t.read(|ed| holds(ed, work, hidden) && !holds(ed, SpaceId(0), hidden)),
        "a terminal started hidden joins the space that started it"
    );
    t.update(|cx| add_buffer(cx.editor(), SpaceId(0), hidden))
        .expect("shared with main");
    assert_eq!(
        t.read(|ed| origin(ed, hidden)),
        Some(work),
        "sharing keeps its original space"
    );
    t.update(|cx| remove_buffer(cx.editor(), work, hidden))
        .expect("removed");
    after_command(&t);
    assert!(
        !t.read(|ed| holds(ed, work, hidden)),
        "a buffer taken out is not taken in again"
    );

    let quiet = buffer(&t, "quiet");
    t.update(|cx| switch(cx.editor(), frame, SpaceId(0)))
        .expect("back");
    after_command(&t);
    assert!(
        t.read(|ed| holds(ed, work, quiet) && !holds(ed, SpaceId(0), quiet)),
        "made before the switch, it stays in the space the frame left"
    );
}

#[test]
fn a_worktree_made_again_at_the_same_place_is_not_the_old_checkout() {
    use ned_platform::fs::FileId;
    use ned_platform::fs::local::CreationId;
    // ext4 can reuse the inode number. Only the creation time distinguishes these checkouts.
    let made = |secs| CreationId {
        id: FileId { dev: 1, ino: 10 },
        created: Some(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)),
    };
    let t = TestCore::new();
    let dir = std::path::Path::new("/w/demo_feat-x");
    let (first, again) = (made(1), made(2));
    let id = t.update(|cx| create(cx.editor(), "feat/x")).expect("a new space");
    t.update(|cx| {
        set_worktree(cx.editor(), id, Some(dir.to_path_buf()))?;
        set_checkout(cx.editor(), id, Some(first))
    })
    .expect("noted");
    assert_eq!(
        t.read(|ed| for_worktree(ed, dir, Some(first))),
        Some(id),
        "the same checkout"
    );
    assert_eq!(
        t.read(|ed| for_worktree(ed, dir, None)),
        Some(id),
        "identity unknown: the path decides"
    );
    assert_eq!(
        t.read(|ed| for_worktree(ed, dir, Some(again))),
        None,
        "made again"
    );
    assert!(!t.read(|ed| may_be_checkout(ed, id, dir, Some(again))));
    assert!(t.read(|ed| may_be_checkout(ed, id, dir, Some(first))));

    let third = made(3);
    let second = t
        .update(|cx| create(cx.editor(), "feat/x<2>"))
        .expect("a new space");
    t.update(|cx| {
        set_worktree(cx.editor(), second, Some(dir.to_path_buf()))?;
        set_checkout(cx.editor(), second, Some(again))
    })
    .expect("noted");
    assert_eq!(
        t.read(|ed| worktree(ed, id)),
        None,
        "the first space forgot the directory"
    );
    assert!(
        !t.read(|ed| may_be_checkout(ed, id, dir, Some(third))),
        "but not its checkout"
    );
    assert!(!t.read(|ed| may_be_checkout(ed, second, dir, Some(third))));
    assert_eq!(t.read(|ed| for_worktree(ed, dir, Some(third))), None);
    assert!(
        t.read(|ed| may_be_checkout(ed, id, std::path::Path::new("/w/demo"), Some(third))),
        "it may stand for a checkout elsewhere"
    );
}

#[test]
fn restoring_a_window_config_in_another_space_keeps_the_two_views_independent() {
    use crate::view::config::{WindowConfig, restore_current};

    let t = TestCore::new();
    let frame = first(&t);
    let original = selected(&t, frame);
    let notes = buffer(&t, "notes");
    t.update(|cx| {
        let ed = cx.editor();
        let config = WindowConfig::of_tab(ed, ed.frames[frame].tab().expect("tab"));
        let work = create(ed, "work").expect("space");
        switch(ed, frame, work).expect("away");
        assert!(restore_current(ed, frame, &config));
        let copy = ops::selected(ed, frame).expect("restored window");
        ed.show_buffer(copy, notes);
        switch(ed, frame, SpaceId(0)).expect("back");
    });
    assert_eq!(selected(&t, frame), original);
    assert_eq!(shows(&t, frame).0, ["scratch"]);
}

#[test]
fn a_closed_frames_layout_follows_the_file_when_its_old_name_is_taken() {
    use std::path::Path;

    use crate::files::visit::visit as open;

    let t = TestCore::new();
    let frame = first(&t);
    let other = t
        .update(|cx| open_new_frame(cx, Frontend::Gui, None))
        .expect("frame");
    let work = t.update(|cx| create(cx.editor(), "work")).expect("space");
    t.update(|cx| switch(cx.editor(), other, work)).expect("switch");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = t.update(|cx| open(cx, &dir.join("one/a.txt")).0);
    visit(&t, selected(&t, other), file);
    t.update(|cx| {
        crate::server::close_frame(cx, other).expect("close");
        let mut saved = layout(cx.editor(), work).expect("stored layout");
        cx.editor().buffers.rename(file, "original");
        let other_file = open(cx, &dir.join("two/a.txt")).0;
        let ed = cx.editor();
        assert_eq!(ed.buffers.by_name("a.txt"), Some(other_file));
        let record = saved.tabs[0]
            .config
            .windows_mut()
            .into_iter()
            .next()
            .expect("window");
        assert_eq!(record.restored, Some(file));
        record.restored = None;
        assert_eq!(crate::view::config::find_buffer(ed, record), Some(file));
        switch(ed, frame, work).expect("back");
    });
    assert_eq!(shows(&t, frame).0, ["original"]);
}

#[test]
fn moving_a_kept_panel_closes_only_the_panel() {
    use crate::view::display_rule::{DisplayAction, DisplayParams, display_buffer};

    for hidden in [false, true] {
        let t = TestCore::new();
        let frame = first(&t);
        let notes = buffer(&t, "notes");
        let tree = buffer(&t, "tree");
        visit(&t, selected(&t, frame), notes);
        let panel = t.update(|cx| {
            cx.editor()
                .buffers
                .get_mut(tree)
                .expect("tree")
                .ext
                .insert(side::KeepsWindow);
            let action = DisplayAction::Side {
                side: side::Side::Left,
                slot: 0,
                size: None,
            };
            display_buffer(cx, tree, action, DisplayParams::POPUP).expect("panel")
        });
        after_command(&t);
        t.update(|cx| {
            let ed = cx.editor();
            let work = create(ed, "work").expect("space");
            if hidden {
                switch(ed, frame, work).expect("away");
            }
            move_buffer(ed, SpaceId(0), work, tree).expect("move");
            if hidden {
                switch(ed, frame, SpaceId(0)).expect("back");
            }
            assert!(!ed.views.contains_key(panel));
            assert!(!holds(ed, SpaceId(0), tree));
        });
        assert_eq!(shows(&t, frame).0, ["notes"]);
    }
}

#[test]
fn moving_a_buffer_while_away_replaces_it_in_both_kinds_of_saved_window() {
    for live in [true, false] {
        let t = TestCore::new();
        let f = first(&t);
        let view = selected(&t, f);
        let gone = buffer(&t, "notes");
        after_command(&t);
        visit(&t, view, gone);
        t.update(|cx| {
            let ed = cx.editor();
            let other = create(ed, "other").expect("space");
            switch(ed, f, other).expect("away");
            if !live {
                let mut saved = layout(ed, SpaceId(0)).expect("layout");
                saved.tabs[0].config.windows_mut()[0].view = None;
                set_layout(ed, SpaceId(0), Some(saved)).expect("closed views");
            }
            move_buffer(ed, SpaceId(0), other, gone).expect("move");
            switch(ed, f, SpaceId(0)).expect("back");
            assert!(!holds(ed, SpaceId(0), gone));
        });
        assert_eq!(shows(&t, f).0, ["scratch"]);
    }
}

#[test]
fn a_kill_and_creation_before_a_switch_keep_the_creating_space() {
    for delivering in [false, true] {
        let t = TestCore::new();
        let f = first(&t);
        let old = buffer(&t, "old");
        after_command(&t);
        t.update(|cx| {
            let ed = cx.editor();
            let work = create(ed, "work").expect("space");
            ed.kill_buffer(old);
            let new = ed.create_buffer(BufferSpec::new("new", BufferKind::Special));
            if delivering {
                // The event loop takes the batch before any of its subscribers run.
                ed.take_events();
            }
            switch(ed, f, work).expect("switch");
            assert_eq!(origin(ed, new), Some(SpaceId(0)));
        });
    }
}

#[test]
fn control_characters_are_refused_before_creating_a_space() {
    let t = TestCore::new();
    t.update(|cx| {
        let ed = cx.editor();
        let before = count(ed);
        assert!(matches!(create(ed, "x\ny"), Err(SpaceError::Control)));
        assert_eq!(count(ed), before);
    });
}
