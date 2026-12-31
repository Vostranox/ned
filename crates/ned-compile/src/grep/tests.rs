// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{CancelToken, ColumnUnit};
use ned_complete::session::{PickerDef, SessionSpec, SortOrder, define_picker, pick_named};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::inproc::InProcSource;
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, StreamingSource};
use ned_core::command::InvokeOrigin;
use ned_core::command::dispatch::{ResolvedCall, run_outermost};
use ned_core::list::{FileRef, LocPos, Target};
use ned_core::prompt::Asker;
use ned_core::registry::{OwnerClass, Registrar};
use ned_display::KeySeq;
use ned_lua::Vm;

fn hit(file: &std::path::Path, shown: &str, line: u32, text: &str, (col, end): (u32, u32)) -> Candidate {
    let at = |col| LocPos::LineCol {
        line,
        col,
        unit: ColumnUnit::Byte,
    };
    Candidate::new(format!("{shown}:{line}:{text}"))
        .with_group(shown)
        .with_target(Target::Location {
            file: FileRef::Path(file.to_path_buf()),
            at: at(col),
            end: Some(at(end)),
        })
}

fn define_rg(h: &mut Harness, source: Rc<dyn Source>) {
    h.update(move |cx| {
        let unit = cx.editor().units.open("test");
        let def = PickerDef {
            name: Arc::from("grep"),
            build: Rc::new(move |_, _| {
                Ok(SessionSpec {
                    sort: SortOrder::Store,
                    ..SessionSpec::new("Rg: ", source.clone())
                })
            }),
        };
        define_picker(&mut Registrar::new(cx.editor(), unit, OwnerClass::User), def).expect("defined");
    });
}

fn open_rg(h: &mut Harness, candidates: Vec<Candidate>) {
    define_rg(
        h,
        Rc::new(StaticSource::new("grep", Category::Location, candidates)),
    );
    lua(h, r#"ned.keymap.set("prompt", "M-a", "prompt.export")"#);
    let picking = h.run("test.pick", |core| async move {
        let asker = core
            .read(|r| Asker::focused(r.editor(), CancelToken::detached()))
            .expect("free")
            .expect("a frame");
        let _ = pick_named(&core, asker, "grep").await;
    });
    assert!(picking.is_none(), "the picker waits for keys");
}

fn hits(h: &Harness, lines: &[u32]) -> Vec<Candidate> {
    let file = h.path("file.rs");
    lines
        .iter()
        .map(|&line| hit(&file, "file.rs", line, "alpha", (0, 5)))
        .collect()
}

fn selected_row(h: &mut Harness) -> String {
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
        let b = ed.views[view].buffer;
        ed.flush(b);
        let head = ed.views[view].sels.primary().head;
        let text = ed.buffers.get(b).unwrap().text();
        text.slice(head..text.line_range(text.line_of(head)).end)
            .to_string()
    })
}

fn selected_export() -> Harness {
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let rows = hits(&h, &[1, 2, 3, 4]);
    open_rg(&mut h, rows);
    h.type_text("alpha").keys("M-a").settle();
    h.keys("<down> <down>");
    assert_eq!(selected_row(&mut h), "file.rs:3:alpha");
    h
}

fn lua(h: &mut Harness, code: &'static str) {
    h.run("test.lua", |core| async move {
        Vm::of(&core)
            .expect("the editor has a VM")
            .eval(&core, "test.lua", code)
    })
    .expect("the script finished")
    .expect("the script ran");
}

#[test]
fn exporting_does_not_take_away_a_live_commands_exit() {
    let mut h = Harness::new(HarnessOpts {
        services: ned_app::headless::ext::services("compile"),
        ..HarnessOpts::default()
    })
    .unwrap();
    for (key, value) in ned_platform::test_tools::posix_shell_vars() {
        h.core().services().env.set_user_var(key, Some(value));
    }
    lua(
        &mut h,
        r#"
        local run = ned.compile.run { buffer = "grep: alpha", mode = "results",
            command = "while [ ! -f release ]; do sleep 0.02; done; exit 7" }
        ned.spawn(function() result = run:wait() end)
    "#,
    );
    let rows = hits(&h, &[1]);
    open_rg(&mut h, rows);
    h.type_text("alpha").keys("M-a");
    h.fixture().write("release", "").unwrap();
    h.wait_for(
        |h| h.buffer("grep: alpha").contains("exited abnormally with code 7"),
        Duration::from_secs(20),
    )
    .unwrap();
    h.settle();
    assert!(h.buffer("grep: alpha<2>").ends_with("file.rs:1:alpha\n"));
    lua(&mut h, "assert(result.code == 7)");
}

#[test]
fn exporting_beside_a_finished_or_restored_command_keeps_undo() {
    use ned_core::session::{record, restore};

    let mut original = Harness::new(HarnessOpts {
        services: ned_app::headless::ext::services("compile"),
        ..HarnessOpts::default()
    })
    .unwrap();
    for (key, value) in ned_platform::test_tools::posix_shell_vars() {
        original.core().services().env.set_user_var(key, Some(value));
    }
    lua(
        &mut original,
        r#"ned.compile.run { buffer = "grep: alpha", mode = "results", command = "echo done" }"#,
    );
    original
        .wait_for(
            |h| h.buffer("grep: alpha").contains("finished"),
            Duration::from_secs(20),
        )
        .unwrap();
    let core = original.core();
    let doc = record::finish(core, core.read(|r| record::capture(r.editor())).unwrap());
    let mut restored = Harness::new(HarnessOpts::default()).unwrap();
    restored
        .run("restore", move |core| async move {
            restore::restore(&core, &doc).await.unwrap();
        })
        .unwrap();
    restored.settle();
    // Both sessions resolve the rows relative to the original directory.
    let rows = hits(&original, &[1]);
    for h in [&mut original, &mut restored] {
        let command = h.buffer("grep: alpha");
        assert!(command.contains("echo done"), "{command}");
        open_rg(h, rows.clone());
        h.type_text("alpha").keys("M-a").settle();
        assert_eq!(h.buffer("grep: alpha"), command);
        let export = h.buffer("grep: alpha<2>");
        assert!(export.ends_with("file.rs:1:alpha\n"), "{export}");
        lua(h, r#"ned.keymap.set("global", "<f9>", "undo.undo")"#);
        h.keys("e").settle().type_text("X").settle();
        assert_ne!(h.buffer("grep: alpha<2>"), export);
        h.keys("<f9>").settle();
        assert_eq!(h.buffer("grep: alpha<2>"), export);
    }
}

#[test]
fn a_command_replaces_a_search_but_preserves_unfinished_edits() {
    let mut h = selected_export();
    h.keys("e").settle();
    lua(
        &mut h,
        r#"
        replacement = { buffer = "grep: alpha", mode = "results", command = "echo replacement" }
        assert(not pcall(ned.compile.run, replacement))
    "#,
    );
    let b = h.update(|cx| {
        let b = cx.editor().buffers.by_name("grep: alpha").unwrap();
        assert!(ned_core::list::editable::is_editing(cx.editor(), b));
        b
    });
    h.keys("C-c C-k").settle();
    let _release = start_stream(&mut h, &[2], &[3, 4]);
    lua(&mut h, "ned.compile.run(replacement)");
    h.settle();
    assert!(h.update(|cx| cx.editor().buffers.get(b).unwrap().provider.is_none()));
    assert!(
        !h.update(|cx| super::export::is_export(cx.editor(), b)),
        "its rows are the command's output now"
    );
    lua(
        &mut h,
        r#"
        assert(ned.buffer.current().name == "grep: alpha")
        assert((ned.keymap.lookup("N") or {}).cmd ~= "list.next_file")
        assert((ned.keymap.lookup("P") or {}).cmd ~= "list.previous_file")
    "#,
    );
    let output = h.buffer("grep: alpha");
    assert!(
        output.contains("echo replacement") && !output.contains("file.rs:"),
        "{output}"
    );
}

/// The user chose the remote search host. A program can name an arbitrary host in its output.
#[test]
fn an_exported_hit_on_another_machine_opens_without_a_question() {
    if !ned_platform::test_tools::unix_only("The private ssh program is a shell script.") {
        return;
    }
    let ssh = "#!/bin/sh\nfor line do :; done\nexec /bin/sh -c \"$line\"\n";
    let mut h = Harness::new(HarnessOpts {
        services: ned_app::headless::ext::services("compile"),
        files: vec![
            ("bin/ssh".into(), ssh.into()),
            ("far.rs".into(), "alpha\n".into()),
        ],
        ..HarnessOpts::default()
    })
    .unwrap();
    ned_platform::test_tools::set_mode(&h.path("bin/ssh"), 0o755).unwrap();
    let bin = h.path("bin").into();
    h.core().services().env.set_exec_path(vec![bin], Vec::new());
    let far = format!("/ssh:box:{}", h.path("far.rs").display());
    let row = hit(std::path::Path::new(&far), &far, 1, "alpha", (0, 5));
    open_rg(&mut h, vec![row]);
    h.type_text("alpha").keys("M-a").settle();
    h.keys("M-g n");
    let opened = |h: &Harness| {
        h.core()
            .read(|r| {
                let ed = r.editor();
                ed.buffers
                    .by_name("far.rs")
                    .and_then(|b| ed.buffers.get(b))
                    .is_some_and(|b| b.text().slice(0..b.text().len()).to_string() == "alpha\n")
            })
            .unwrap()
    };
    let visited = h.wait_for(opened, Duration::from_secs(20));
    assert!(visited.is_ok(), "{}", h.screen());
}

#[test]
fn refresh_keeps_the_match_when_the_command_ends_before_the_first_batch() {
    let mut h = selected_export();
    let rows = hits(&h, &[2, 3, 4]);
    let source = InProcSource::new(
        "grep",
        Category::Location,
        Arc::new(move |_, sink| {
            sink.push_blocking(CandidateBatch(rows.clone())).unwrap();
        }),
        true,
    );
    define_rg(&mut h, Rc::new(source));

    // Only the core loop can apply queued export batches. Keep it idle through selection hooks.
    let call = h.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().unwrap();
        ResolvedCall {
            command: ed.reg.commands.id("list.refresh").unwrap(),
            frame,
            view: ed.focused_view(frame).unwrap(),
            keys: KeySeq::Keys(Default::default()),
            origin: InvokeOrigin::Key,
            input: Default::default(),
            args: None,
            prefix: None,
            shift_translated: false,
            press: None,
        }
    });
    tokio::task::LocalSet::new().block_on(h.services_runtime(), async {
        tokio::time::timeout(Duration::from_secs(20), run_outermost(h.core(), call))
            .await
            .expect("the command ends")
            .expect("refresh succeeds");
    });
    assert!(
        !h.core().activity().streams_idle,
        "the rows still await application"
    );
    h.settle();
    assert!(
        h.buffer("grep: alpha")
            .ends_with("\nfile.rs:2:alpha\nfile.rs:3:alpha\nfile.rs:4:alpha\n")
    );
    assert_eq!(selected_row(&mut h), "file.rs:3:alpha");
}

fn start_stream(h: &mut Harness, first: &[u32], rest: &[u32]) -> Rc<tokio::sync::Notify> {
    let first = hits(h, first);
    let rest = hits(h, rest);
    let release = Rc::new(tokio::sync::Notify::new());
    let wait = release.clone();
    let source = StreamingSource::new(
        "grep",
        "Searching",
        Category::Location,
        move |_, sink: CandidateSink, _| {
            let (first, rest, wait) = (first.clone(), rest.clone(), wait.clone());
            async move {
                sink.push(CandidateBatch(first)).await.unwrap();
                wait.notified().await;
                sink.push(CandidateBatch(rest)).await.unwrap();
            }
        },
    );
    define_rg(h, Rc::new(source));
    h.keys("g");
    release
}

struct RefusingVfs {
    inner: Arc<dyn ned_platform::fs::Vfs>,
}

impl ned_platform::fs::Vfs for RefusingVfs {
    fn read(
        &self,
        p: &std::path::Path,
    ) -> futures_util::future::BoxFuture<'_, std::io::Result<ned_platform::fs::Bytes>> {
        self.inner.read(p)
    }

    fn stat(
        &self,
        p: &std::path::Path,
    ) -> futures_util::future::BoxFuture<'_, std::io::Result<ned_platform::fs::Stat>> {
        self.inner.stat(p)
    }

    fn canonicalize(
        &self,
        p: &std::path::Path,
    ) -> futures_util::future::BoxFuture<'_, std::io::Result<std::path::PathBuf>> {
        self.inner.canonicalize(p)
    }

    fn list_dir(
        &self,
        p: &std::path::Path,
    ) -> futures_util::future::BoxFuture<'_, std::io::Result<Vec<ned_platform::fs::DirEntry>>> {
        self.inner.list_dir(p)
    }

    fn save(
        &self,
        p: &std::path::Path,
        data: ned_platform::fs::Bytes,
        request: &ned_platform::fs::SaveRequest,
    ) -> futures_util::future::BoxFuture<'_, std::io::Result<ned_platform::fs::SavedFile>> {
        if p.file_name().is_some_and(|name| name == "kept.rs") {
            return Box::pin(async { Err(std::io::Error::other("the disk refused the write")) });
        }
        self.inner.save(p, data, request)
    }
}

fn exported(text: &str, lines: &[u32], open: bool) -> Harness {
    let mut h = Harness::new(HarnessOpts {
        files: vec![("file.rs".into(), text.into())],
        ..Default::default()
    })
    .unwrap();
    if open {
        h.keys("C-x C-f file.rs RET").settle();
    }
    let file = h.path("file.rs");
    let rows = lines
        .iter()
        .map(|&n| {
            let row = text.lines().nth(n as usize - 1).unwrap();
            hit(&file, "file.rs", n, row, (0, 5))
        })
        .collect();
    open_rg(&mut h, rows);
    h.type_text("alpha").keys("M-a").settle();
    h
}

fn edit_row(h: &mut Harness, row: usize, bytes: std::ops::Range<usize>, new: &str) {
    h.keys("e").settle();
    h.update(|cx| {
        let b = cx.editor().buffers.by_name("grep: alpha").unwrap();
        let start = ned_core::list::editable::field_ranges(cx.editor(), b)[row].start;
        cx.edit(b)
            .unwrap()
            .replace(start + bytes.start..start + bytes.end, new)
            .unwrap();
    });
    h.keys("C-c C-c").settle();
}

fn refused(h: &mut Harness, row: usize, disk: &str) {
    edit_row(h, row, 0..0, "wrong ");
    assert_eq!(h.echo().as_deref(), Some("Applied 0 edits, 1 refused"));
    assert_eq!(h.fixture().read("file.rs").as_deref(), Some(disk));
}

#[test]
fn an_equal_line_cannot_take_a_moved_hits_edit() {
    let original = "start\nalpha\nalpha\n";
    let mut h = exported(original, &[2, 3], true);
    // Even the other row still agrees with the search at its original number.
    lua(&mut h, r#"ned.buffer.get("file.rs"):insert(6, "alpha\n")"#);
    refused(&mut h, 1, original);
    assert_eq!(h.buffer("file.rs"), "start\nalpha\nalpha\nalpha\n");

    let mut h = exported(original, &[2, 3], false);
    let shifted = "heading\nstart\nalpha\nalpha\n";
    h.fixture().write("file.rs", shifted).unwrap();
    refused(&mut h, 1, shifted);

    let mut h = exported(original, &[2, 3], false);
    h.keys("<down> M-x list.refine RET").settle();
    assert_eq!(selected_row(&mut h), "file.rs:3:alpha");
    h.fixture().write("file.rs", shifted).unwrap();
    refused(&mut h, 0, shifted);
}

#[test]
fn refining_a_saved_export_keeps_its_annotations_and_undo() {
    let mut h = selected_export();
    let path = h.path("notes.txt");
    h.keys("C-x C-w C-a C-k")
        .type_text(&path.to_string_lossy())
        .keys("RET")
        .settle();
    let saved = h.fixture().read("notes.txt").expect("saved results");
    lua(
        &mut h,
        r#"
        local b = ned.buffer.current()
        b.read_only = false
        local _, first = assert(b:text():find("file.rs:1:", 1, true))
        b:insert(first, "note ")
        ned.view.current():set_selections({ assert(b:text():find("file.rs:3:", 1, true)) - 1 })
    "#,
    );
    h.keys("M-x list.refine RET").settle();
    assert_eq!(selected_row(&mut h), "file.rs:3:alpha");
    lua(
        &mut h,
        r#"
        assert(ned.list.items(ned.buffer.current()):count() == 1)
        local b = ned.buffer.get("notes.txt")
        assert(b.modified and b:text():find("note alpha", 1, true))
        ned.window.current():set_buffer(b)
        b:undo()
    "#,
    );
    assert_eq!(h.buffer("notes.txt"), saved);
}

#[test]
fn killing_the_hit_and_its_newline_cannot_authorize_its_successor() {
    let original = "alpha\nalpha\ntail\n";
    for open in [true, false] {
        // With only the first hit exported, the anchors are the only evidence.
        let lines: &[u32] = if open { &[1] } else { &[1, 2] };
        let mut h = exported(original, lines, open);
        h.keys("C-x o").settle();
        if !open {
            // Open independently of the results, without visiting either hit.
            h.keys("C-x C-f file.rs RET").settle();
        }
        h.keys("C-k").settle().keys("C-k").settle();
        assert_eq!(h.buffer("file.rs"), "alpha\ntail\n");
        h.keys("M-x popup.select RET").settle();
        refused(&mut h, 0, original);
        assert_eq!(h.buffer("file.rs"), "alpha\ntail\n");
    }
}

#[test]
fn a_first_visit_follows_the_hit_past_an_inserted_copy() {
    let original = "alpha\ntail\n";
    let mut h = exported(original, &[1], false);
    h.keys("RET").settle().type_text("alpha\n").settle();
    assert_eq!(h.buffer("file.rs"), "alpha\nalpha\ntail\n");
    h.keys("M-x popup.select RET").settle();
    refused(&mut h, 0, original);
}

#[test]
fn edits_during_a_refresh_move_even_hits_that_have_not_arrived() {
    let original = "alpha\nalpha\ntail\n";
    let mut h = exported(original, &[2], true);
    let release = start_stream(&mut h, &[1], &[2]);
    h.wait_for(
        |h| h.buffer("grep: alpha").contains("file.rs:1:alpha"),
        Duration::from_secs(20),
    )
    .unwrap();
    lua(&mut h, r#"ned.buffer.get("file.rs"):insert(0, "alpha\n")"#);
    release.notify_one();
    h.settle();
    refused(&mut h, 1, original);
}

#[test]
fn visits_start_at_the_replaced_match_and_follow_a_new_prefix() {
    let mut h = exported("alpha tail\n", &[1], true);
    for (bytes, replacement, expected) in [
        (0..5, "ALPHA", "ALPHA tail\n"),
        (0..0, "added ", "added ALPHA tail\n"),
    ] {
        edit_row(&mut h, 0, bytes, replacement);
        assert_eq!(h.echo().as_deref(), Some("Applied 1 edits"));
        assert_eq!(h.fixture().read("file.rs").as_deref(), Some(expected));
        h.keys("RET").settle();
        assert_eq!(selected_row(&mut h), "ALPHA tail");
        h.keys("M-x popup.select RET").settle();
    }
}

#[test]
fn save_cleanup_keeps_both_grep_rows_editable() {
    let mut h = exported("alpha\nalpha\nother  \n", &[1, 2], false);
    for row in [0, 1] {
        edit_row(&mut h, row, 0..0, "x");
    }
    assert_eq!(
        h.fixture().read("file.rs").as_deref(),
        Some("xalpha\nxalpha\nother\n")
    );
}

#[test]
fn a_second_grep_edit_follows_identical_lines_after_a_split() {
    for moved in [false, true] {
        let original = if moved {
            "alpha a\nalpha\nalpha\n"
        } else {
            "alpha\nalpha\nalpha\n"
        };
        let mut h = exported(original, &[1, 2, 3], moved);
        if moved {
            lua(&mut h, r#"ned.buffer.get("file.rs"):insert(8, "note\n")"#);
        }
        edit_row(&mut h, 0, 1..1, "\n");
        assert_eq!(h.echo().as_deref(), Some("Applied 1 edits"));
        if moved {
            lua(
                &mut h,
                r#"
                local last = assert(ned.buffer.current():text():find("file.rs:4:alpha", 1, true))
                ned.view.current():set_selections({ last - 1 })
            "#,
            );
            h.keys("RET").settle();
            lua(
                &mut h,
                r##"assert(ned.view.current():selections()[1].head == #"a\nlpha a\nnote\nalpha\n")"##,
            );
            h.keys("M-x popup.select RET").settle();
            refused(&mut h, 2, "a\nlpha a\nnote\nalpha\nalpha\n");
        } else {
            edit_row(&mut h, 2, 0..0, "last ");
            assert!(h.buffer("grep: alpha").contains("file.rs:4:last alpha"));
            assert_eq!(
                h.fixture().read("file.rs").as_deref(),
                Some("a\nlpha\nalpha\nlast alpha\n")
            );
        }
    }
}

/// Retrying an applied but unsaved edit would apply it twice.
#[test]
fn a_commit_reports_edits_applied_but_not_saved_apart_from_refused_ones() {
    let mut h = Harness::new(HarnessOpts {
        files: vec![
            ("saved.rs".into(), "alpha\n".into()),
            ("kept.rs".into(), "alpha\nbeta\n".into()),
        ],
        services: ned_app::assemble::ServiceOverrides {
            vfs: Some(Arc::new(|inner| {
                Arc::new(RefusingVfs { inner }) as Arc<dyn ned_platform::fs::Vfs>
            })),
            ..Default::default()
        },
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    let (saved, kept) = (h.path("saved.rs"), h.path("kept.rs"));
    let candidates = vec![
        hit(&saved, "saved.rs", 1, "alpha", (0, 5)),
        hit(&kept, "kept.rs", 1, "alpha", (0, 5)),
        // The file's second line changed since the search: the row is refused.
        hit(&kept, "kept.rs", 2, "alpha old", (0, 5)),
    ];
    open_rg(&mut h, candidates);
    h.type_text("alpha").keys("M-a").settle();
    h.keys("e").settle();
    h.update(|cx| {
        let b = cx.editor().buffers.by_name("grep: alpha").expect("the export");
        let ranges = ned_core::list::editable::field_ranges(cx.editor(), b);
        let mut tx = cx.edit(b).expect("a transaction");
        for range in ranges.iter().rev() {
            tx.insert(range.start, "x").expect("typed into a field");
        }
    });
    h.keys("C-c C-c").settle();
    let messages = h.buffer("Messages");
    assert_eq!(
        h.echo().as_deref(),
        Some("Applied 2 edits, 1 not saved, 1 refused"),
        "{messages}"
    );
    assert_eq!(h.fixture().read("saved.rs").as_deref(), Some("xalpha\n"));
    assert_eq!(
        h.fixture().read("kept.rs").as_deref(),
        Some("alpha\nbeta\n"),
        "not on disk"
    );
}
