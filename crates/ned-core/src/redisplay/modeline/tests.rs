// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::PathBuf;

use ned_base::ColumnUnit;
use ned_display::RouteEpoch;
use ned_text::{Selection, SelectionSet, Text};

use super::*;
use crate::buffer::BufferSpec;
use crate::command::args::ArgValue;
use crate::files::FileBinding;
use crate::mode::def::{ModeKind, tests::def};
use crate::project::ProjectRoot;
use crate::registry::OwnerClass;
use crate::view::tab::Tab;
use crate::view::view::ViewRole;
use crate::view::window::WindowTree;

fn editor() -> (Editor, ViewId) {
    let mut ed = Editor::new(RouteEpoch::new());
    let unit = ed.units.open("ned-core");
    crate::install(&mut Registrar::new(&mut ed, unit, OwnerClass::Base)).expect("the core registers");
    let frame = ed.start(PathBuf::from("/home/user"), (640, 480), 1.0);
    let view = ed.focused_view(frame).expect("a window");
    (ed, view)
}

fn metrics() -> MetricsTable {
    MetricsTable::fixed(8, 20, 15)
}

fn define_minor(ed: &mut Editor, name: &str, lighter: &str, global: bool) -> ned_base::ModeId {
    let unit = ed.units.open(name);
    let mut mode = def(name, ModeKind::Minor { global }, None, &[]);
    mode.lighter = Some(Arc::from(lighter));
    Registrar::new(ed, unit, OwnerClass::User)
        .mode(mode)
        .expect("a mode")
}

#[test]
fn memoized_groups_are_what_a_fresh_build_shows() {
    let (mut ed, view) = editor();
    set_default(&mut ed, TABS.name, Value::from("names"));
    set_default(&mut ed, UNSAVED_COUNT.name, Value::Bool(true));
    set_default(&mut ed, SHOW_STATE.name, Value::from("always"));
    let notes = ed.create_buffer(BufferSpec::scratch("notes.txt").with_text(Text::from("one\ntwo\n")));
    ed.show_buffer(view, notes);
    let frame = ed.focused_frame().expect("a frame");
    let minor = define_minor(&mut ed, "memo-minor", " Memo", false);
    let glob = define_minor(&mut ed, "memo-global", " Glob", true);
    let text_mode = crate::mode::named(&ed, "text").expect("a built-in mode");
    let insert = ed.reg.states.id("insert").expect("a built-in state");
    let expanded = ed.reg.options.id(MINOR_MODES_EXPANDED.name).expect("an option");
    type Change = Box<dyn Fn(&mut Editor, ViewId)>;
    let changes: Vec<(&str, Change)> = vec![
        (
            "the head moves",
            Box::new(|ed, view| ed.views[view].sels = SelectionSet::new(5)),
        ),
        (
            // An unmodified file buffer shows no dot, so the file alone changes nothing.
            "an edit in a file",
            Box::new(move |ed, _| {
                let buffer = ed.buffers.get_mut(notes).expect("notes");
                buffer.file = Some(FileBinding {
                    path: buffer.dir.join("notes.txt"),
                    ..FileBinding::default()
                });
                type_at(ed, notes, 0, "x");
            }),
        ),
        (
            "read-only",
            Box::new(move |ed, _| {
                ed.buffers
                    .get_mut(notes)
                    .expect("notes")
                    .flags
                    .insert(BufferFlags::READ_ONLY);
            }),
        ),
        (
            "changed on disk",
            Box::new(move |ed, _| {
                ed.buffers
                    .get_mut(notes)
                    .expect("notes")
                    .flags
                    .insert(BufferFlags::CONFLICT);
            }),
        ),
        (
            "the lock's option",
            Box::new(move |ed, _| set_buffer_opt(ed, notes, READ_ONLY_MARK.name, Value::Bool(false))),
        ),
        (
            "another file unsaved",
            Box::new(move |ed, _| {
                let other = ed.create_buffer(BufferSpec::scratch("other.txt").with_text(Text::from("o\n")));
                ed.buffers.get_mut(other).expect("other").file = Some(FileBinding::default());
                type_at(ed, other, 0, "y");
            }),
        ),
        (
            "renamed",
            Box::new(move |ed, _| {
                ed.buffers.rename(notes, "renamed.txt");
            }),
        ),
        (
            "another state",
            Box::new(move |ed, _| {
                ed.buffers.get_mut(notes).expect("notes").modal.state = insert;
            }),
        ),
        (
            "hide insert without normal state",
            Box::new(|ed, _| set_default(ed, SHOW_STATE.name, Value::from("auto"))),
        ),
        (
            "another major mode",
            Box::new(move |ed, _| {
                ed.buffers.get_mut(notes).expect("notes").major = text_mode;
            }),
        ),
        (
            "a minor mode",
            Box::new(move |ed, _| {
                ed.buffers.get_mut(notes).expect("notes").minors.push(minor);
            }),
        ),
        (
            "expanded minor modes",
            Box::new(move |ed, _| {
                let at = crate::option::Provenance::now(crate::option::Source::Session);
                ed.buffers
                    .get_mut(notes)
                    .expect("notes")
                    .opts
                    .set(expanded, Value::Bool(true), at);
            }),
        ),
        (
            "a global minor mode",
            Box::new(move |ed, _| crate::mode::activate::set_global_unhooked(ed, glob, true)),
        ),
        (
            "a second cursor, a feature's lighter",
            Box::new(|ed, view| {
                ed.views[view].sels.add(Selection::at(1));
            }),
        ),
        (
            "one cursor again",
            Box::new(|ed, view| {
                let sels = &mut ed.views[view].sels;
                let other = usize::from(sels.primary_index() == 0);
                sels.remove(other);
            }),
        ),
        (
            "the global minor mode off",
            Box::new(move |ed, _| crate::mode::activate::set_global_unhooked(ed, glob, false)),
        ),
        (
            "a process status",
            Box::new(move |ed, _| set_process(ed, notes, vec![Span::new(":run", &[])])),
        ),
        (
            "a project",
            Box::new(move |ed, _| {
                let dir = ed.buffers.get(notes).expect("notes").dir.clone();
                let root = ProjectRoot {
                    dir: dir.clone(),
                    name: Arc::from("memo"),
                };
                ed.projects.insert(dir, Some(root));
            }),
        ),
        (
            "tabs",
            Box::new(move |ed, _| {
                let second = Tab {
                    explicit_name: Some(Arc::from("second")),
                    ..ed.frames[frame].tabs[0].clone()
                };
                ed.frames[frame].tabs.push(second);
            }),
        ),
        (
            "a renamed tab",
            Box::new(move |ed, _| ed.frames[frame].tabs[1].explicit_name = Some(Arc::from("third"))),
        ),
        (
            "a tab named after its buffer",
            Box::new(move |ed, _| {
                let other = ed.create_buffer(BufferSpec::scratch("other.txt"));
                let shown = ed.create_view(other, ViewRole::Window, 0);
                let tab = &mut ed.frames[frame].tabs[1];
                (tab.explicit_name, tab.root, tab.selected) = (None, WindowTree::Leaf(shown), shown);
            }),
        ),
        (
            "the buffer an unnamed tab shows",
            Box::new(move |ed, _| {
                let another = ed.create_buffer(BufferSpec::scratch("another.txt"));
                ed.show_buffer(ed.frames[frame].tabs[1].selected, another);
            }),
        ),
        (
            "the tabs as dots",
            Box::new(|ed, _| set_default(ed, TABS.name, Value::from("dots"))),
        ),
        (
            "a second space, the spaces with names",
            Box::new(|ed, _| {
                set_default(ed, SPACES.name, Value::from("names"));
                crate::space::create(ed, "two").expect("a new space");
            }),
        ),
        (
            "the frame's space renamed",
            Box::new(move |ed, _| {
                let own = crate::space::space_of(ed, frame);
                crate::space::rename(ed, own, "home").expect("renamed");
            }),
        ),
        (
            "another space's state",
            Box::new(|ed, _| {
                says(ed);
                let warn = ed.reg.faces.id("modeline-warn").expect("a face");
                said(ed).space = mark_state(Some(warn), "two/claude blocked");
            }),
        ),
        (
            "the loose mark",
            Box::new(|ed, _| {
                let warn = ed.reg.faces.id("modeline-warn").expect("a face");
                said(ed).loose = mark_state(Some(warn), "docs/claude blocked");
            }),
        ),
        (
            "a prompt",
            Box::new(move |ed, _| ed.frames[frame].echo.prompts.push(ned_base::PromptId::default())),
        ),
        (
            "no prompt",
            Box::new(move |ed, _| ed.frames[frame].echo.prompts.clear()),
        ),
        ("faces", Box::new(|ed, _| crate::face::invalidate(ed))),
        (
            "the head moves again",
            Box::new(|ed, view| ed.views[view].sels = SelectionSet::new(1)),
        ),
    ];
    // Wide enough for what every change shows, the marks and the tabs included.
    let mut last = row(&mut ed, view, 960, &metrics()).expect("a window");
    for (what, change) in changes {
        change(&mut ed, view);
        let memoized = row(&mut ed, view, 960, &metrics()).expect("a window");
        state(&mut ed).rows.clear();
        let fresh = row(&mut ed, view, 960, &metrics()).expect("a window");
        assert_eq!(memoized, fresh, "{what}");
        assert_ne!(last, fresh, "{what} changes the mode line");
        last = fresh;
    }
}

fn mixed_line(seed: u64, len: usize) -> String {
    const PIECES: [&str; 11] = [
        "a",
        "xyz ",
        "\t",
        "é",
        "日本",
        "e\u{301}",
        "👨\u{200d}👩\u{200d}👧",
        "❤\u{fe0f}",
        "\u{1}",
        "🇩🇪",
        "\u{301}",
    ];
    let mut line = String::new();
    let mut x = seed;
    while line.len() < len {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        line.push_str(PIECES[usize::try_from(x >> 33).expect("small") % PIECES.len()]);
    }
    line
}

fn display_col(text: &Text, head: Pos) -> u32 {
    text.to_line_col(head, ColumnUnit::Display { tab: 4 }).1
}

fn marks_of(text: &Text) -> ColumnMarks {
    ColumnMarks::new(BufferId::default(), 4, text.line_range(1).start, Version(1))
}

#[test]
fn columns_from_marks_are_the_texts_own() {
    for seed in 1..=4 {
        let line = mixed_line(seed, 3 * MARK_SPACING + 100);
        let text = Text::from(format!("first\n{line}\r\nlast").as_str());
        let range = text.line_range(1);
        let mut marks = marks_of(&text);
        let heads: Vec<Pos> = line.char_indices().map(|(i, _)| range.start + i).collect();
        for &head in heads.iter().chain(heads.iter().rev()).step_by(3) {
            let (col, _) = marks.column(&text, head, Pos::MAX, true);
            assert_eq!(col, display_col(&text, head), "seed {seed}, byte {head}");
        }
        let (col, _) = marks.column(&text, range.end, Pos::MAX, true);
        assert_eq!(
            col,
            display_col(&text, range.end + 1),
            "the CR of a CRLF takes no cell"
        );
        assert!(marks.marks.len() >= 3, "marks every {MARK_SPACING} bytes");
    }
}

#[test]
fn an_open_transaction_keeps_no_marks_of_its_text() {
    let line = "日本".repeat(2_000);
    let text = Text::from(format!("first\n{line}\n").as_str());
    let mut marks = marks_of(&text);
    let end = text.line_range(1).end;
    let (col, _) = marks.column(&text, end, 6 + MARK_SPACING, false);
    assert_eq!(col, display_col(&text, end));
    assert!(marks.marks.is_empty() && marks.last.is_none());
    marks.column(&text, end, Pos::MAX, true);
    let before = marks.marks.len();
    let (_, walked) = marks.column(&text, end, 6 + MARK_SPACING, false);
    assert!(
        walked > end - 6 - MARK_SPACING,
        "marks after the open edit are not used"
    );
    assert_eq!(marks.marks.len(), before);
}

fn type_at(ed: &mut Editor, b: BufferId, at: Pos, typed: &str) {
    use crate::edit::open_tx::{Caps, Origin, TxOwner, TxRef, TxSpec};
    let spec = TxSpec {
        owner: TxOwner::Call,
        origin: Origin::User,
        caps: Caps::empty(),
        merge: None,
        view: None,
        command: None,
    };
    ed.open_tx(b, spec).expect("an editable buffer");
    TxRef::new(ed, b).insert(at, typed).expect("an edit");
    crate::edit::commit::commit(ed, b).expect("committed");
}

fn set_buffer_opt(ed: &mut Editor, b: BufferId, name: &str, value: Value) {
    let id = ed.reg.options.id(name).expect("an option");
    let at = crate::option::Provenance::now(crate::option::Source::Session);
    ed.buffers.get_mut(b).expect("the buffer").opts.set(id, value, at);
}

fn set_default(ed: &mut Editor, name: &str, value: Value) {
    let id = ed.reg.options.id(name).expect("an option");
    ed.reg.options.get_mut(id).expect("an option").default = crate::option::DefaultValue::Value(value);
    crate::option::store::invalidate(ed);
}

#[derive(Default)]
struct Said {
    agents: SmallVec<[(SessionId, FaceId); 6]>,
    space: Option<MarkState>,
    loose: Option<MarkState>,
}

fn says(ed: &mut Editor) {
    let unit = ed.units.open("mark-states");
    let states = MarkStates {
        agent_dots: |ed| AgentDots {
            shown: ed.ext.get::<Said>().map(|s| s.agents.clone()).unwrap_or_default(),
            remaining: 0,
        },
        agent_about: |_, _| None,
        tab: |_, _| None,
        space: |ed, _, _| ed.ext.get::<Said>()?.space.clone(),
        loose: |ed, _| ed.ext.get::<Said>()?.loose.clone(),
        show_loose: None,
    };
    define_mark_states(&mut Registrar::new(ed, unit, OwnerClass::User), states);
    ed.ext.insert(Said::default());
}

fn session(n: u64) -> SessionId {
    use ned_base::WireId;
    SessionId::from_wire((1u64 << 32) | n).expect("session")
}

#[test]
fn a_narrow_bar_keeps_the_modified_mark_position_and_current_tab_target() {
    let (mut ed, view) = editor();
    let frame = ed.focused_frame().expect("frame");
    let name = format!("budget-{}.txt", "monthly-".repeat(12));
    let b = ed.create_buffer(BufferSpec::scratch(&name));
    ed.buffers.get_mut(b).expect("file").file = Some(FileBinding {
        path: PathBuf::from("/tmp").join(&name),
        ..FileBinding::default()
    });
    ed.show_buffer(view, b);
    type_at(&mut ed, b, 0, "x");
    let bar = row(&mut ed, view, 640, &metrics()).expect("mode line");
    assert!(
        bar.text.contains("budget-") && bar.text.contains(".txt"),
        "{}",
        bar.text
    );
    assert!(bar.text.contains('●') && bar.text.contains("1:"), "{}", bar.text);
    crate::view::tab::rename_tab(&mut ed, frame, 0, "Documenting").expect("first tab");
    for name in ["Integration", "Prototype", "Deployment", "Review", "Handoff"] {
        crate::view::tab::new_tab(&mut ed, frame, Some(name), b).expect("new tab");
    }
    let view = ed.focused_view(frame).expect("last tab");
    let bar = row(&mut ed, view, 640, &metrics()).expect("mode line");
    assert!(
        bar.text.contains("Handoff") && !bar.text.contains("Documenting"),
        "{}",
        bar.text
    );
    assert!(bar.map.stops.iter().any(|stop| {
        matches!(pointer::pressed(&ed, view, bar.map.target_at(stop.x), MouseButton::Left, 1),
            Some(pointer::Press::Command(commands::SELECT_TAB, Some(args))) if args.get(0) == Some(&ArgValue::Number(5)))
    }));
}

#[test]
fn an_agent_press_keeps_the_session_in_the_displayed_row() {
    let (mut ed, view) = editor();
    says(&mut ed);
    let face = ed.reg.faces.id("default").expect("default face");
    let displayed_hit = |ed: &mut Editor, id| {
        said(ed).agents = smallvec::smallvec![(id, face)];
        let row = row(ed, view, 640, &metrics()).expect("bar");
        let dot = row
            .map
            .stops
            .iter()
            .find(|s| s.target == HitTarget::Agent(id))
            .expect("dot");
        row.map.target_at(dot.x)
    };
    let old = displayed_hit(&mut ed, session(1));
    let new = displayed_hit(&mut ed, session(2));
    for (hit, id) in [(old, session(1)), (new, session(2))] {
        let Some(pointer::Press::Command("agents.switch", Some(args))) =
            pointer::pressed(&ed, view, hit, MouseButton::Left, 1)
        else {
            panic!("agent visit")
        };
        assert_eq!(
            args.get(0),
            Some(&ArgValue::Value(Value::Handle(Handle::Session(id))))
        );
    }
}

fn said(ed: &mut Editor) -> &mut Said {
    ed.ext.get_or_default::<Said>()
}

fn mark_state(face: Option<FaceId>, about: &str) -> Option<MarkState> {
    Some(MarkState {
        face,
        about: about.to_owned(),
    })
}
