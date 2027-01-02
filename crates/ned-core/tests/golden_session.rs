// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Session format, recovery and interrupted restores across editor restarts.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test writes its files and reads the snapshots outside the core"
)]

mod common;

use std::path::{Path, PathBuf};

use common::TestCore;
use ned_base::CancelToken;
use ned_core::files::visit;
use ned_core::runtime::ServiceMsg;
use ned_core::session::doc::{JumpPlace, JumpRecord, SessionDoc};
use ned_core::session::{record, restore};
use ned_core::view::config::LayoutRecord;
use ned_core::view::{Axis, ops, tab};
use ned_platform::dirs::Dirs;
use tokio::task::LocalSet;

fn scratch(name: &str) -> PathBuf {
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("golden-session-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

fn shape(node: &LayoutRecord) -> String {
    match node {
        LayoutRecord::Leaf(w) => w.buffer.clone(),
        LayoutRecord::Split { horizontal, children } => {
            let parts: Vec<String> = children.iter().map(|(c, _)| shape(c)).collect();
            format!("[{}]", parts.join(if *horizontal { " | " } else { " / " }))
        }
    }
}

fn golden(doc: &SessionDoc, dir: &Path) -> String {
    let mut out = Vec::new();
    for frame in &doc.frames {
        out.push(format!("frame selected={}", frame.selected_tab));
        for tab in &frame.tabs {
            out.push(format!("  tab {:?} {}", tab.name, shape(&tab.layout.root)));
        }
    }
    for b in &doc.buffers {
        out.push(format!("buffer {} {} {}", b.kind, b.name, b.data));
    }
    out.join("\n")
        .replace(ned_platform::path::shown(dir).as_ref(), "$DIR")
}

/// A fresh core with two files side by side and a second tab.
fn session_core(dir: &Path) -> TestCore {
    let t = TestCore::new();
    let local = LocalSet::new();
    let a = dir.join("a.rs");
    let b = dir.join("b.rs");
    std::fs::write(&a, "fn a() {}\n").expect("a.rs");
    std::fs::write(&b, "fn b() {}\n").expect("b.rs");
    let cancel = CancelToken::detached();
    let a_buf = local
        .block_on(&t.rt, visit::find_noselect(&t.core, &a, &cancel))
        .expect("a.rs visited");
    let b_buf = local
        .block_on(&t.rt, visit::find_noselect(&t.core, &b, &cancel))
        .expect("b.rs visited");
    let window = t.window();
    let scratch = t.scratch();
    t.core
        .update(|cx| {
            ops::show(cx.editor(), window, a_buf).expect("shows a.rs");
            let right = ops::split(cx, window, Axis::Horizontal, true, None).expect("splits");
            ops::show(cx.editor(), right, b_buf).expect("shows b.rs");
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("a frame");
            tab::new_tab(ed, frame, Some("notes"), scratch).expect("a second tab");
            tab::select_tab(ed, frame, 0).expect("the first tab again");
        })
        .expect("free");
    t
}

fn recorded(dir: &Path) -> SessionDoc {
    let t = session_core(dir);
    let capture = t.core.read(|r| record::capture(r.editor())).expect("free");
    record::finish(&t.core, capture)
}

fn shown_files(t: &TestCore) -> Vec<Option<PathBuf>> {
    t.core
        .read(|r| {
            let ed = r.editor();
            let frame = ed
                .frames
                .get(ed.focused_frame().expect("a frame"))
                .expect("its frame");
            frame
                .tab()
                .map(|t| t.windows())
                .unwrap_or_default()
                .iter()
                .filter_map(|v| ed.views.get(*v))
                .filter_map(|v| ed.buffers.get(v.buffer))
                .map(|b| b.file.as_ref().map(|f| f.path.clone()))
                .collect()
        })
        .expect("free")
}

#[test]
fn a_session_records_its_tabs_windows_and_buffers() {
    let dir = scratch("record");
    let doc = recorded(&dir);
    let expected = [
        "frame selected=0",
        "  tab None [a.rs | b.rs]",
        "  tab Some(\"notes\") scratch",
        "buffer scratch scratch {\"dir\":\"/\",\"text\":null}",
        "buffer file a.rs {\"path\":\"$DIR/a.rs\"}",
        "buffer file b.rs {\"path\":\"$DIR/b.rs\"}",
    ]
    .join("\n");
    assert_eq!(golden(&doc, &dir), expected);
    assert!(!doc.clean, "a recording during the run is not a clean end");
    assert_eq!(doc.summary(), "2 tabs, 3 buffers: a.rs, b.rs");
}

#[test]
fn a_slow_selected_split_leaves_the_other_file_usable_and_can_be_stopped() {
    use ned_core::buffer::BufferSpec;
    use ned_core::registry::{OwnerClass, Registrar};
    use ned_core::session::recipe::{self, BufferRecipe, Saver};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    let dir = scratch("slow-split");
    let mut doc = recorded(&dir);
    doc.frames[0].tabs[0].layout.selected = 1;
    for entry in &mut doc.buffers {
        if entry.kind == "file" {
            entry.kind = "test-page".to_owned();
        }
    }
    if let LayoutRecord::Split { children, .. } = &mut doc.frames[0].tabs[0].layout.root
        && let LayoutRecord::Leaf(left) = &mut children[0].0
    {
        left.selections = vec![(6, Some(2))];
    }
    let t = TestCore::new();
    let calls = Rc::new(RefCell::new(Vec::new()));
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("session-test");
            let calls = Rc::clone(&calls);
            recipe::define(
                &mut Registrar::new(ed, unit, OwnerClass::Base),
                BufferRecipe {
                    kind: Arc::from("test-page"),
                    priority: 1,
                    claims: Rc::new(|_, _| false),
                    save: Saver::Rust(Rc::new(|_, _| None)),
                    restore: Rc::new(move |core, what| {
                        calls.borrow_mut().push(what.name.to_string());
                        Box::pin(async move {
                            if &*what.name == "b.rs" {
                                std::future::pending::<()>().await;
                            }
                            core.update(|cx| {
                                cx.editor().create_buffer(
                                    BufferSpec::scratch(&what.name)
                                        .with_text(ned_text::Text::from("ready for editing")),
                                )
                            })
                            .map_err(|e| e.to_string())
                        })
                    }),
                },
            );
        })
        .expect("recipe installed");

    LocalSet::new().block_on(&t.rt, async {
        let mut restore = std::pin::pin!(restore::restore(&t.core, &doc));
        // The restore lets queued requests go first, then lays the windows out and starts the recipes.
        for _ in 0..8 {
            assert!(futures_util::poll!(restore.as_mut()).is_pending());
            if !calls.borrow().is_empty() {
                break;
            }
        }
        assert_eq!(&*calls.borrow(), &["b.rs", "a.rs"], "selected split starts first");
        t.core
            .read(|r| {
                let ed = r.editor();
                let views = ops::visible_windows(ed);
                assert_eq!(views.len(), 2);
                let (right, left) = (&ed.views[views[0]], &ed.views[views[1]]);
                let slow = ed.buffers.get(right.buffer).expect("placeholder");
                assert_eq!(&**slow.name(), "b.rs");
                assert!(slow.text().is_empty(), "progress stays out of the buffer");
                assert!(
                    ed.messages
                        .lines()
                        .any(|m| m.contains("Restoring") && m.contains("to stop"))
                );
                let ready = ed.buffers.get(left.buffer).expect("local buffer");
                assert!(!restore::is_placeholder(ready));
                assert_eq!(left.sels.primary().head, 6);
                assert_eq!(left.sels.primary().mark, None);
            })
            .expect("layout available during the wait");
        t.core.services().interrupt.quit.bump();
        let outcome = restore.await.expect("partial restore");
        assert_eq!(outcome.buffers, 2);
        assert_eq!(outcome.failed.len(), 1);
        assert!(
            t.text({
                let view = t.window();
                t.core
                    .read(|r| r.editor().views[view].buffer)
                    .expect("held buffer")
            })
            .contains("Could not restore b.rs: stopped")
        );
    });
}

#[test]
fn a_recording_names_only_files_that_finished_writing() {
    use std::rc::Rc;

    use ned_core::registry::{OwnerClass, Registrar};
    use ned_core::session::doc::DOC;
    use ned_core::session::recipe::{self, BufferRecipe, Saver};
    use serde_json::json;

    let t = session_core(&scratch("recipe-files"));
    let captured = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("history");
            recipe::define(
                &mut Registrar::new(ed, unit, OwnerClass::User),
                BufferRecipe {
                    kind: "history".into(),
                    priority: 100,
                    claims: Rc::new(|_, buffer| buffer.file.is_some()),
                    save: Saver::WithFiles {
                        current: Rc::new(|_, _| Some(json!("old"))),
                        prepare: |ed, b, _| {
                            let first = &**ed.buffers.get(b).expect("live").name() == "a.rs";
                            Box::pin(async move {
                                tokio::task::yield_now().await;
                                if first {
                                    Ok(json!("new"))
                                } else {
                                    Err("history write failed".to_owned())
                                }
                            })
                        },
                    },
                    restore: Rc::new(|_, _| unreachable!()),
                },
            );
            record::capture(ed).doc
        })
        .expect("free");
    let file = |doc: &SessionDoc, name: &str| {
        doc.buffers
            .iter()
            .find(|b| b.name == name)
            .expect("recorded")
            .data
            .clone()
    };
    assert_eq!(file(&captured, "a.rs"), "old");
    assert_eq!(file(&captured, "b.rs"), "old");
    LocalSet::new().block_on(&t.rt, async {
        record::start(&t.core).await;
        record::record_now(&t.core).await;
    });
    let saved = t.core.services().store.document::<SessionDoc>(DOC).get();
    assert_eq!(file(&saved, "a.rs"), "new");
    assert_eq!(file(&saved, "b.rs"), "old");
    assert!(messages(&t).contains("history write failed"));
}

#[test]
fn a_bare_editor_keeps_snapshots_and_recovery_copies_in_the_state_directory_untouched() {
    let dir = scratch("bare-session");
    let t = session_core(&dir);
    let dirs = Dirs::under(&dir, "ned-bare").expect("dirs");
    let snapshots = dirs.state().join(record::SNAPSHOT_DIR);
    std::fs::create_dir_all(&snapshots).expect("snapshots");
    std::fs::write(snapshots.join("1.json"), "{}").expect("previous snapshot");
    t.core
        .update(|cx| {
            let ed = cx.editor();
            ed.ext.insert(dirs);
            ed.ext.insert(ned_core::editor::StartupInfo {
                safe: false,
                bare: true,
            });
        })
        .expect("free");
    LocalSet::new().block_on(&t.rt, async {
        record::start(&t.core).await;
        assert!(record::snapshots(&t.core).await.expect("list").is_empty());
        assert!(record::save_now(&t.core, None).await.expect("in memory"));
        assert_eq!(std::fs::read_dir(snapshots).expect("snapshots").count(), 1);
        assert!(
            t.core
                .read(|r| ned_core::files::recover::root(r.editor()))
                .expect("free")
                .is_none()
        );
    });
}

#[test]
fn snapshots_keep_the_newest_48() {
    let dir = scratch("snapshots");
    let doc = recorded(&dir);
    let state = scratch("state");
    let dirs = Dirs::under(&state, "ned-golden").expect("dirs");
    let snapshots = dirs.state().join(record::SNAPSHOT_DIR);
    std::fs::create_dir_all(&snapshots).expect("the snapshot directory");
    let old = serde_json::to_vec(&SessionDoc::default()).expect("json");
    for i in 0..50u64 {
        std::fs::write(snapshots.join(format!("{}.json", 1_000 + i)), &old).expect("an old snapshot");
    }
    let mut t = TestCore::new();
    t.core
        .update(|cx| {
            cx.editor().ext.insert(dirs.clone());
        })
        .expect("free");
    let local = LocalSet::new();
    local.block_on(&t.rt, async {
        record::start(&t.core).await;
        let restored = restore::restore(&t.core, &doc).await.expect("restored");
        assert_eq!(restored.tabs, 2);
        // The restore's guard ends in a turn of its own.
        while let Some(ServiceMsg::Apply(queued)) = t.lane.try_recv() {
            t.core.update(queued.f).expect("free");
        }
        record::record_now(&t.core).await;
    });
    let mut kept: Vec<u64> = std::fs::read_dir(&snapshots)
        .expect("listed")
        .filter_map(|e| e.ok()?.file_name().to_str()?.strip_suffix(".json")?.parse().ok())
        .collect();
    kept.sort_unstable();
    assert_eq!(kept.len(), record::SNAPSHOTS_KEPT, "{kept:?}");
    assert_eq!(kept[0], 1_003, "the oldest went");
    let newest = kept.last().copied().expect("one");
    assert!(
        newest > 1_000_000_000_000,
        "the new snapshot is named after the time"
    );
    let written: SessionDoc =
        serde_json::from_slice(&std::fs::read(snapshots.join(format!("{newest}.json"))).expect("read"))
            .expect("a session");
    assert_eq!(written.tab_count(), 2, "the snapshot holds the session recorded");
    assert_eq!(written.buffers.len(), 3);
}

#[test]
fn a_file_whose_name_is_no_unicode_comes_back_beside_its_twin() {
    let dir = scratch("not-unicode");
    let odd = dir.join(ned_platform::test_tools::not_unicode("caf", ".rs"));
    match std::fs::write(&odd, "odd\n") {
        Err(err) if ned_platform::test_tools::invalid_name_encoding(&err) => return,
        made => made.expect("the odd file"),
    }
    // Restoring by display name would open this other file.
    let twin = PathBuf::from(ned_platform::path::shown(&odd).as_ref());
    std::fs::write(&twin, "twin\n").expect("its twin");
    let visit = |t: &TestCore, file: &Path| {
        let cancel = CancelToken::detached();
        let visited = visit::find_noselect(&t.core, file, &cancel);
        LocalSet::new().block_on(&t.rt, visited).expect("visited")
    };
    let t = TestCore::new();
    let b = visit(&t, &odd);
    let window = t.window();
    t.core
        .update(|cx| ops::show(cx.editor(), window, b).expect("shown"))
        .expect("free");
    let capture = t.core.read(|r| record::capture(r.editor())).expect("free");
    let doc = record::finish(&t.core, capture);

    let t = TestCore::new();
    LocalSet::new()
        .block_on(&t.rt, restore::restore(&t.core, &doc))
        .expect("restored");
    let b = t
        .core
        .read(|r| r.editor().buffers.visiting(&odd))
        .expect("free")
        .expect("the odd file, not its twin");
    assert_eq!(t.text(b), "odd\n");
}

fn real_and_waiting(t: &TestCore) -> (Vec<String>, Vec<String>) {
    t.core
        .read(|r| {
            let ed = r.editor();
            let (mut real, mut waiting) = (Vec::new(), Vec::new());
            for (b, buffer) in ed.buffers.iter() {
                let name = buffer.name().to_string();
                match restore::placeholder_entry(ed, b) {
                    Some(_) => waiting.push(name),
                    None => real.push(name),
                }
            }
            real.sort();
            waiting.sort();
            (real, waiting)
        })
        .expect("free")
}

#[test]
fn a_hidden_tabs_saved_point_and_scroll_survive_direct_and_aliased_visits() {
    for (name, target) in [("placeholder-visit", "c.rs"), ("placeholder-merge", "target.rs")] {
        check_hidden_visit(&scratch(name), target);
    }
}

fn check_hidden_visit(dir: &Path, target: &str) {
    let mut doc = recorded(dir);
    let c = dir.join("c.rs");
    let path = dir.join(target);
    std::fs::write(&path, "fn c() {}\n".repeat(200)).expect("file");
    if path != c && !ned_platform::test_tools::symlink_or_skip(&path, &c) {
        return;
    }
    let LayoutRecord::Leaf(w) = &mut doc.frames[0].tabs[1].layout.root else {
        panic!("notes window")
    };
    w.buffer = "c.rs".to_owned();
    w.file = Some(c.clone());
    w.selections = vec![(1210, Some(1200)), (1240, None)];
    w.top_line = 118;
    for name in ["c.rs", "c.rs<2>"] {
        doc.buffers.push(ned_core::session::doc::BufferEntry {
            name: name.to_owned(),
            kind: "file".to_owned(),
            data: serde_json::json!({ "path": c.to_string_lossy() }),
            props: None,
        });
    }
    let t = TestCore::new();
    let local = LocalSet::new();
    local
        .block_on(&t.rt, restore::restore(&t.core, &doc))
        .expect("restored");
    let (_, waiting) = real_and_waiting(&t);
    assert_eq!(waiting, ["c.rs"], "one placeholder for the file recorded twice");
    let existing = (path != c).then(|| {
        local
            .block_on(
                &t.rt,
                visit::find_noselect(&t.core, &path, &CancelToken::detached()),
            )
            .expect("target visited")
    });
    let visited = local
        .block_on(&t.rt, visit::find_noselect(&t.core, &c, &CancelToken::detached()))
        .expect("c.rs visited");
    if let Some(existing) = existing {
        assert_eq!(visited, existing);
    }
    let (real, waiting) = real_and_waiting(&t);
    assert!(
        waiting.is_empty(),
        "the visit took the placeholder's place: {waiting:?}"
    );
    let named = t
        .core
        .read(|r| r.editor().buffers.get(visited).map(|b| b.name().to_string()))
        .expect("free");
    assert_eq!(named.as_deref(), Some(target), "under its own name: {real:?}");
    assert_eq!(
        real.iter()
            .filter(|n| n.starts_with("c.rs") || n.starts_with(target))
            .count(),
        1,
        "{real:?}"
    );
    t.core
        .read(|r| {
            let ed = r.editor();
            let frame = ed.focused_frame().expect("restored frame");
            let hidden = &ed.views[ed.frames[frame].tabs[1].selected];
            assert_eq!(hidden.buffer, visited);
            assert_eq!(hidden.sels.primary().head, 1210);
            assert_eq!(hidden.sels.primary().mark, None);
            assert_eq!(hidden.sels.len(), 1, "no cursors at unchecked offsets");
            assert_eq!(hidden.layout.top().block, 118);
        })
        .expect("free");
}

fn set_policy(t: &TestCore, policy: &str) {
    use ned_core::option::store::{SetRequest, set_now};
    use ned_core::option::{OptScope, Source};
    use ned_core::value::Value;
    t.core
        .update(|cx| {
            let option = cx.editor().reg.options.id("session.restore").expect("declared");
            let request = SetRequest {
                option,
                scope: OptScope::Global,
                value: Some(Value::Str(policy.into())),
                source: Source::Session,
            };
            set_now(cx, request).expect("set");
        })
        .expect("free");
}

fn with_previous(doc: &SessionDoc, policy: &str) -> TestCore {
    let t = TestCore::new();
    set_policy(&t, policy);
    t.core
        .services()
        .store
        .document::<SessionDoc>(ned_core::session::doc::DOC)
        .update(|d| d.clone_from(doc));
    t
}

fn start_with(doc: &SessionDoc, policy: &str) -> TestCore {
    let t = with_previous(doc, policy);
    LocalSet::new().block_on(&t.rt, record::start(&t.core));
    t
}

#[test]
fn a_second_start_waits_for_an_in_progress_restore() {
    let dir = scratch("concurrent-start");
    let doc = recorded(&dir);
    let t = with_previous(&doc, "always");
    let outcome = || {
        t.core
            .read(|r| {
                r.editor()
                    .ext
                    .get::<restore::StartupRestore>()
                    .map(|s| s.0.clone())
            })
            .expect("free")
    };
    LocalSet::new().block_on(&t.rt, async {
        // With no disk I/O, the first yield is just before tab layout.
        let mut first = std::pin::pin!(record::start(&t.core));
        assert!(futures_util::poll!(first.as_mut()).is_pending());
        let previous = t.core.read(|r| record::previous(r.editor())).expect("free");
        assert_eq!(previous.as_deref(), Some(&doc));
        assert_eq!(outcome(), None);

        let second = async {
            record::start(&t.core).await;
            assert_eq!(outcome(), Some(Vec::new()));
            assert_eq!(tab_count(&t), 2);
            assert_eq!(shown_files(&t), [Some(dir.join("a.rs")), Some(dir.join("b.rs"))]);
        };
        futures_util::future::join(second, first).await;
    });
}

fn tab_count(t: &TestCore) -> usize {
    t.core
        .read(|r| {
            let ed = r.editor();
            ed.frames
                .get(ed.focused_frame().expect("a frame"))
                .map_or(0, |f| f.tabs.len())
        })
        .expect("free")
}

fn exit(t: &TestCore) {
    use ned_core::event::EventKind;
    use ned_core::value::Value;
    t.core
        .update(|cx| {
            let callbacks: Vec<_> = cx
                .editor()
                .reg
                .subscriptions
                .iter()
                .filter(|s| s.kind == EventKind::Exit)
                .map(|s| s.callback.clone())
                .collect();
            for callback in callbacks {
                cx.fire(&callback, vec![Value::Nil], None);
            }
        })
        .expect("free");
}

fn notes_recorder(dir: &Path) -> (TestCore, Dirs) {
    let dirs = Dirs::under(dir, "ned-golden").expect("dirs");
    let t = TestCore::with_state(dirs.state());
    common::update(&t, |cx| cx.editor().ext.insert(dirs.clone()));
    let notes = dir.join("notes.txt");
    std::fs::write(&notes, "notes\n").expect("notes");
    LocalSet::new().block_on(&t.rt, async {
        visit::find(&t.core, t.window(), &notes, &CancelToken::never())
            .await
            .expect("visit");
        record::start(&t.core).await;
    });
    (t, dirs)
}

/// A second writer in the same test process needs a distinct pid in its exit recording.
fn split_writer(dir: &Path, dirs: &Dirs) -> ned_store::Document<SessionDoc> {
    use ned_core::session::doc::DOC;
    let path = dirs.state().join(DOC).with_extension("json");
    let mut writer = ned_store::Document::open(path).expect("session");
    writer.set(SessionDoc {
        pid: ned_platform::test_tools::ALWAYS_RUNNING_PID,
        clean: true,
        ..recorded(dir)
    });
    writer
}

fn restore_newest(dirs: Dirs) -> TestCore {
    use ned_core::command::dispatch::{ResolvedCall, run_outermost};
    use ned_core::command::{ArgValue, InvokeOrigin};
    use ned_core::prompt::buffer::accept;
    use ned_display::{InputOrigin, KeySeq};

    let t = TestCore::new();
    let call = common::update(&t, |cx| {
        let ed = cx.editor();
        ed.ext.insert(dirs);
        ResolvedCall {
            command: ed.reg.commands.id("session.restore_snapshot").expect("command"),
            keys: KeySeq::Keys(Default::default()),
            origin: InvokeOrigin::MetaX,
            input: InputOrigin::Interactive,
            args: None,
            prefix: None,
            shift_translated: false,
            frame: common::frame(ed),
            view: common::selected(ed),
            press: None,
        }
    });
    LocalSet::new().block_on(&t.rt, async {
        let mut restore = std::pin::pin!(run_outermost(&t.core, call));
        let id = loop {
            tokio::select! {
                result = &mut restore => panic!("no snapshot picker: {result:?}"),
                () = tokio::task::yield_now() => {}
            }
            if let Some(id) = t.core.read(|r| common::innermost(r.editor())).expect("free") {
                break id;
            }
        };
        common::update(&t, |cx| accept(cx, id, ArgValue::Text("".into())));
        restore.await.expect("restored");
    });
    t
}

#[test]
fn the_first_editor_to_quit_can_be_restored_in_either_order() {
    for split_first in [true, false] {
        let dir = scratch(&format!("exit-order-{split_first}"));
        let (t, dirs) = notes_recorder(&dir);
        let mut split = split_writer(&dir, &dirs);
        if split_first {
            split.save().expect("split exits first");
        }
        exit(&t);
        t.rt.block_on(t.core.services().store.flush(std::time::Duration::from_secs(10)));
        if !split_first {
            split.save().expect("split exits last");
        }
        let last = ned_store::Document::<SessionDoc>::open(split.path().to_owned()).expect("last exit");
        assert!(last.get().clean);
        assert_eq!(last.get().pid == std::process::id(), split_first);
        let restored = restore_newest(dirs);
        if split_first {
            assert_eq!(tab_count(&restored), 2);
            assert_eq!(
                shown_files(&restored),
                [Some(dir.join("a.rs")), Some(dir.join("b.rs"))]
            );
        } else {
            assert_eq!(shown_files(&restored), [Some(dir.join("notes.txt"))]);
        }
    }
}

#[test]
fn one_editor_takes_no_extra_snapshots_as_its_windows_change() {
    let dir = scratch("single-recorder");
    let (first, dirs) = notes_recorder(&dir);
    LocalSet::new()
        .block_on(&first.rt, record::save_now(&first.core, None))
        .expect("first recording");
    drop(first);
    // The previous run exited at a different position in the same layout.
    let path = dirs
        .state()
        .join(ned_core::session::doc::DOC)
        .with_extension("json");
    let mut disk = ned_store::Document::<SessionDoc>::open(path).expect("session");
    let mut last = disk.get().clone();
    last.pid = ned_platform::test_tools::ALWAYS_RUNNING_PID;
    last.clean = true;
    let LayoutRecord::Leaf(window) = &mut last.frames[0].tabs[0].layout.root else {
        panic!("one window");
    };
    window.selections = vec![(2, None)];
    disk.set(last);
    disk.save().expect("previous exit");
    let (t, _) = notes_recorder(&dir);
    LocalSet::new().block_on(&t.rt, async {
        assert!(record::save_now(&t.core, None).await.expect("first save"));
        let window = t.window();
        common::update(&t, |cx| ops::split(cx, window, Axis::Horizontal, true, None)).expect("split");
        assert!(record::save_now(&t.core, None).await.expect("after split"));
        exit(&t);
        t.core
            .services()
            .store
            .flush(std::time::Duration::from_secs(10))
            .await;
        assert_eq!(record::snapshots(&t.core).await.expect("list").len(), 1);
    });
}

mod shared {
    use super::*;
    use ned_core::session::doc::DOC;
    use std::time::{Duration, UNIX_EPOCH};

    fn session(dirs: &Dirs) -> PathBuf {
        dirs.state().join(DOC).with_extension("json")
    }

    fn read(path: &Path) -> SessionDoc {
        serde_json::from_slice(&std::fs::read(path).expect("recorded")).expect("session")
    }

    fn visit(t: &TestCore, path: &Path) {
        std::fs::write(path, "text").expect("file");
        LocalSet::new()
            .block_on(
                &t.rt,
                visit::find(&t.core, t.window(), path, &CancelToken::never()),
            )
            .expect("visit");
    }

    fn save(t: &TestCore) {
        assert!(
            LocalSet::new()
                .block_on(&t.rt, record::save_now(&t.core, None))
                .expect("record")
        );
    }

    fn quit(t: &TestCore) {
        common::update(t, ned_core::server::decide_end);
        exit(t);
        t.rt.block_on(futures_util::future::join(
            record::flush_guest_exit(&t.core),
            t.core.services().store.flush(Duration::from_secs(10)),
        ));
    }

    fn snapshots(t: &TestCore) -> Vec<(u64, PathBuf)> {
        t.rt.block_on(record::snapshots(&t.core)).expect("snapshots")
    }

    fn pair(dir: &Path) -> (TestCore, TestCore, Dirs) {
        let (owner, dirs) = notes_recorder(dir);
        save(&owner);
        // Both cores run in this process. Give the owner a live peer's PID on disk.
        let mut disk = ned_store::Document::<SessionDoc>::open(session(&dirs)).expect("owner");
        let mut live = disk.get().clone();
        live.pid = ned_platform::test_tools::ALWAYS_RUNNING_PID;
        disk.set(live);
        disk.save().expect("live owner");
        let guest = TestCore::with_state(dirs.state());
        common::update(&guest, |cx| cx.editor().ext.insert(dirs.clone()));
        set_policy(&guest, "always");
        LocalSet::new().block_on(&guest.rt, record::start(&guest.core));
        assert!(messages(&guest).contains("Another ned"));
        assert_eq!(shown_files(&guest), [None]);
        (owner, guest, dirs)
    }

    #[test]
    fn either_exit_order_keeps_the_owner_and_one_selectable_guest_snapshot() {
        for owner_first in [true, false] {
            let dir = scratch(&format!("guest-quit-{owner_first}"));
            let (owner, guest, dirs) = pair(&dir);
            let shared = session(&dirs);
            let before = std::fs::read(&shared).expect("owner");
            let original = snapshots(&owner);
            assert_eq!(original.len(), 1);
            let mut slot = None;
            for n in 1..=5 {
                let name = format!("guest-{n}.txt");
                visit(&guest, &dir.join(&name));
                save(&guest);
                let files = snapshots(&guest);
                assert_eq!(files.len(), 2);
                let (_, file) = files.iter().find(|(_, p)| p != &original[0].1).expect("guest");
                assert_eq!(slot.get_or_insert_with(|| file.clone()), file);
                assert_eq!(shape(&read(file).frames[0].tabs[0].layout.root), name);
                assert_eq!(std::fs::read(&shared).expect("untouched"), before);
            }
            if owner_first {
                quit(&owner);
            }
            let last = dir.join("last.txt");
            visit(&guest, &last);
            quit(&guest);
            if !owner_first {
                quit(&owner);
            }
            let owner_doc = read(&shared);
            assert!(owner_doc.clean && owner_doc.entry("notes.txt").is_some());
            let file = slot.expect("one guest file");
            let saved = read(&file);
            assert!(saved.clean && saved.entry("guest-1.txt").is_some());
            assert_eq!(snapshots(&guest).len(), 2);
            // Make the last write distinct even on a coarse file system clock.
            let at = (original[0].0 / 2000 + 5) * 2000;
            ned_platform::fs::ops::set_file_time(&file, UNIX_EPOCH + Duration::from_millis(at))
                .expect("time");
            assert_eq!(snapshots(&guest)[0], (at, file));
            assert_eq!(shown_files(&restore_newest(dirs)), [Some(last)]);
        }
    }

    #[test]
    fn only_an_owner_crash_restores_the_shared_session() {
        for owner_crashed in [true, false] {
            let dir = scratch(&format!("guest-crash-{owner_crashed}"));
            let (owner, guest, dirs) = pair(&dir);
            visit(&guest, &dir.join("other.txt"));
            save(&guest);
            if owner_crashed {
                save(&owner);
                drop(owner);
                quit(&guest);
            } else {
                quit(&owner);
                drop(guest);
            }
            let doc = read(&session(&dirs));
            assert_eq!(
                messages(&start_with(&doc, "never")).contains("ended unexpectedly"),
                owner_crashed
            );
            assert_eq!(
                shown_files(&start_with(&doc, "after_crash")),
                [owner_crashed.then(|| dir.join("notes.txt"))]
            );
            let next = TestCore::new();
            common::update(&next, |cx| cx.editor().ext.insert(dirs));
            assert!(
                snapshots(&next)
                    .iter()
                    .any(|(_, path)| read(path).entry("other.txt").is_some())
            );
        }
    }

    #[test]
    fn a_manual_save_backs_up_the_owner_and_does_not_transfer_ownership() {
        let dir = scratch("guest-manual");
        let (owner, guest, dirs) = pair(&dir);
        quit(&owner);
        // The last recording can have the startup layout but newer scratch text.
        let mut disk = ned_store::Document::<SessionDoc>::open(session(&dirs)).expect("owner");
        let initial = disk.get().clone();
        let mut latest = initial.clone();
        latest.pid = ned_platform::test_tools::ALWAYS_RUNNING_PID;
        latest
            .buffers
            .iter_mut()
            .find(|b| b.name == "scratch")
            .expect("notes")
            .data["text"] = "later notes".into();
        disk.set(latest);
        disk.save().expect("last recording");
        assert_eq!(initial.fingerprint(), disk.get().fingerprint());
        std::fs::remove_file(&snapshots(&owner)[0].1).expect("pruned since startup");
        visit(&guest, &dir.join("chosen.txt"));
        let manual = || {
            LocalSet::new().block_on(
                &guest.rt,
                record::save_now(&guest.core, Some(&CancelToken::never())),
            )
        };
        let folder = dirs.state().join(record::SNAPSHOT_DIR);
        std::fs::remove_dir(&folder).expect("empty");
        std::fs::write(&folder, "blocked").expect("block snapshots");
        assert!(manual().is_err());
        assert!(read(&session(&dirs)).entry("notes.txt").is_some());
        std::fs::remove_file(&folder).expect("unblock");

        assert!(manual().expect("manual"));
        let chosen = read(&session(&dirs));
        assert!(chosen.clean && chosen.entry("chosen.txt").is_some());
        let backups: Vec<_> = snapshots(&guest)
            .iter()
            .map(|(_, file)| read(file))
            .filter(|doc| doc.entry("notes.txt").is_some())
            .collect();
        assert_eq!(backups.len(), 2, "both versions survive");
        assert!(backups.iter().any(|doc| doc.buffers == initial.buffers));
        assert!(backups.iter().any(|doc| doc.buffers == disk.get().buffers));
        visit(&guest, &dir.join("later.txt"));
        save(&guest);
        let target = guest
            .rt
            .block_on(record::restorable(&guest.core))
            .expect("read")
            .expect("manual");
        assert!(target.entry("chosen.txt").is_some() && target.entry("later.txt").is_none());
        quit(&guest);
        assert_eq!(read(&session(&dirs)), chosen);
        let files = snapshots(&guest);
        assert_eq!(files.len(), 3);
        assert!(
            files
                .iter()
                .any(|(_, file)| read(file).entry("later.txt").is_some())
        );
    }

    #[test]
    fn a_guest_protects_a_hidden_terminals_history_before_its_first_recording() {
        let dir = scratch("guest-hidden-history");
        let (_owner, guest, dirs) = pair(&dir);
        let mut doc = read(&session(&dirs));
        doc.buffers.push(ned_core::session::doc::BufferEntry {
            kind: "terminal".into(),
            name: "shell".into(),
            data: serde_json::json!({"scrollback": "1-2-3.txt"}),
            props: None,
        });
        LocalSet::new()
            .block_on(&guest.rt, restore::restore(&guest.core, &doc))
            .expect("restore");
        let names = guest
            .core
            .read(|r| restore::placeholders(r.editor(), "terminal"))
            .expect("editor");
        assert_eq!(names.len(), 1);
        let locks = record::guest_locks(dirs.state()).expect("guest reservations");
        let lock = locks.iter().next().expect("reserved before the debounce");
        assert!(!lock.with_extension("json").exists());
        assert_eq!(
            record::guest_histories(lock, |_| {})
                .expect_err("still in use")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn pruning_leaves_a_live_guest_its_slot_even_when_it_is_oldest() {
        let dir = scratch("guest-prune");
        let (owner, guest, dirs) = pair(&dir);
        let original = snapshots(&owner)[0].1.clone();
        visit(&guest, &dir.join("first.txt"));
        save(&guest);
        let (_, slot) = snapshots(&guest)
            .into_iter()
            .find(|(_, file)| *file != original)
            .expect("guest");
        ned_platform::fs::ops::set_file_time(&slot, UNIX_EPOCH + Duration::from_secs(1)).expect("old");
        quit(&owner);
        std::fs::remove_file(original).expect("force a startup backup");
        for n in 0..record::SNAPSHOTS_KEPT {
            std::fs::write(slot.with_file_name(format!("{}.json", 2000 + n)), "{}").expect("snapshot");
        }
        let next = TestCore::with_state(dirs.state());
        common::update(&next, |cx| cx.editor().ext.insert(dirs));
        LocalSet::new().block_on(&next.rt, record::start(&next.core));
        assert_eq!(snapshots(&next).len(), record::SNAPSHOTS_KEPT);
        assert!(read(&slot).entry("first.txt").is_some());
        std::fs::remove_file(&slot).expect("a missing snapshot");
        visit(&guest, &dir.join("last.txt"));
        quit(&guest);
        assert!(read(&slot).entry("last.txt").is_some());
    }
}

#[test]
fn alternating_writers_reuse_snapshots_and_only_a_manual_save_can_skip_a_failed_copy() {
    let dir = scratch("alternating-recorders");
    let (t, dirs) = notes_recorder(&dir);
    let mut other = split_writer(&dir, &dirs);
    LocalSet::new().block_on(&t.rt, async {
        assert!(record::save_now(&t.core, None).await.expect("first save"));
        for _ in 0..2 {
            other.save().expect("other writer");
            assert!(record::save_now(&t.core, None).await.expect("automatic"));
            assert_eq!(record::snapshots(&t.core).await.expect("list").len(), 2);
        }
        other.save().expect("other writer");
        let snapshots = dirs.state().join(record::SNAPSHOT_DIR);
        std::fs::rename(&snapshots, snapshots.with_extension("old")).expect("move snapshots");
        std::fs::write(&snapshots, "blocked").expect("block the directory");
        let saved = || std::fs::read(other.path()).expect("session");
        let previous = saved();
        assert!(record::save_now(&t.core, None).await.is_err());
        assert_eq!(saved(), previous);
        let manual = record::save_now(&t.core, Some(&CancelToken::never())).await;
        assert!(manual.expect("manual"));
        let latest: SessionDoc = serde_json::from_slice(&saved()).expect("manual save");
        assert_eq!(latest.pid, std::process::id());
    });
}

#[test]
fn a_scratch_only_exit_keeps_another_editors_newer_session() {
    use ned_core::session::doc::DOC;
    use ned_store::Document;

    let dir = scratch("two-recorders");
    let t = TestCore::with_state(&dir);
    let path = dir.join(DOC).with_extension("json");
    let file = dir.join("notes.txt");
    std::fs::write(&file, "notes\n").expect("a file");
    let buffer = LocalSet::new().block_on(&t.rt, async {
        let buffer = visit::find_noselect(&t.core, &file, &CancelToken::never())
            .await
            .expect("visited");
        record::start(&t.core).await;
        assert!(record::save_now(&t.core, None).await.expect("first recording"));
        buffer
    });

    // The other editor saves new scratch text under the same snapshot fingerprint.
    let mut other = Document::<SessionDoc>::open(path.clone()).expect("first session");
    let mut latest = other.get().clone();
    latest.pid = ned_platform::test_tools::ALWAYS_RUNNING_PID;
    latest.saved_at += 1;
    latest.clean = true;
    let notes = latest
        .buffers
        .iter_mut()
        .find(|b| b.name == "scratch")
        .expect("scratch");
    notes.data["text"] = "new notes".into();
    other.set(latest);
    other.save().expect("second recording");

    common::update(&t, |cx| cx.editor().kill_buffer(buffer));
    exit(&t);
    t.rt.block_on(t.core.services().store.flush(std::time::Duration::from_secs(10)));
    let found = Document::<SessionDoc>::open(path).expect("session after exit");
    assert_eq!(found.get(), other.get());
}

#[test]
fn a_session_another_running_ned_records_is_no_crash() {
    let dir = scratch("instance");
    let mut doc = recorded(&dir);
    doc.pid = ned_platform::test_tools::ALWAYS_RUNNING_PID;
    for policy in ["never", "after_crash", "always"] {
        let t = start_with(&doc, policy);
        let said = messages(&t);
        assert!(
            said.contains(&format!(
                "[ned] Another ned (pid {}) records the session",
                doc.pid
            )),
            "{policy}: {said}"
        );
        assert!(!said.contains("ended unexpectedly"), "{policy}: {said}");
        assert_eq!(tab_count(&t), 1, "{policy}: a second instance starts empty");
        exit(&t);
        let left = t
            .core
            .services()
            .store
            .document::<SessionDoc>(ned_core::session::doc::DOC);
        assert_eq!(
            *left.get(),
            doc,
            "a second instance cannot mark the first one's session clean"
        );
    }
}

fn messages(t: &TestCore) -> String {
    t.core
        .read(|r| {
            r.editor()
                .messages
                .lines()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .expect("free")
}

#[test]
fn a_session_a_crash_left_is_announced_or_restored_as_the_option_says() {
    let dir = scratch("crash");
    let doc = recorded(&dir);
    assert!(!doc.clean);
    assert_eq!(doc.pid, std::process::id(), "a recording names its process");
    for (policy, restores) in [("never", false), ("after_crash", true)] {
        let t = start_with(&doc, policy);
        let said = messages(&t);
        let tabs = tab_count(&t);
        if restores {
            assert!(
                said.contains("[ned] Restored 2 tabs, 3 buffers"),
                "{policy}: {said}"
            );
            assert_eq!(tabs, 2, "{policy}");
        } else {
            assert!(
                said.contains(
                    "[ned] The previous session ended unexpectedly; session.restore to bring it back"
                ),
                "{policy}: {said}"
            );
            assert_eq!(tabs, 1, "{policy}: nothing is restored");
        }
        let previous = t.core.read(|r| record::previous(r.editor())).expect("free");
        assert_eq!(
            previous.as_deref(),
            Some(&doc),
            "the session found is kept for session.restore"
        );
    }
}

#[derive(Debug, PartialEq)]
struct Seen {
    class: Option<String>,
    opacity: u32,
    windows: Vec<String>,
    tabs: usize,
    attached: bool,
    parked: bool,
    focused: bool,
}

fn seen(t: &TestCore) -> Vec<Seen> {
    t.core
        .read(|r| {
            let ed = r.editor();
            let mut seen: Vec<Seen> = ed
                .frames
                .keys()
                .map(|id| seen_frame(ed, id))
                .filter(|f| f.attached || f.parked)
                .collect();
            seen.sort_by(|a, b| (&a.class, a.parked).cmp(&(&b.class, b.parked)));
            seen
        })
        .expect("free")
}

fn seen_frame(ed: &ned_core::editor::Editor, frame: ned_base::FrameId) -> Seen {
    use ned_core::server;
    use ned_core::view::frame::{FRAME_OPACITY, own_class};
    let windows = ed.frames[frame]
        .tab()
        .map(|tab| tab.windows())
        .unwrap_or_default();
    Seen {
        class: own_class(ed, frame).map(|class| class.to_string()),
        opacity: ned_core::option::store::frame_opt(ed, FRAME_OPACITY, frame),
        windows: windows
            .iter()
            .filter_map(|v| ed.views.get(*v))
            .filter_map(|v| ed.buffers.get(v.buffer))
            .map(|b| b.name().to_string())
            .collect(),
        tabs: ed.frames[frame].tabs.len(),
        attached: server::frontend_of(ed, frame).is_some(),
        parked: server::parked(ed) == Some(frame),
        focused: server::current(ed) == Some(frame),
    }
}

/// Snapshots use frame order. Window managers tend to focus the last window opened.
fn opened_last(t: &TestCore) -> Option<String> {
    use ned_core::server;
    use ned_core::view::frame::own_class;
    t.core
        .read(|r| {
            let ed = r.editor();
            let last = *server::attached(ed).last()?;
            own_class(ed, last).map(|class| class.to_string())
        })
        .expect("free")
}

fn set_own(t: &TestCore, frame: ned_base::FrameId, name: &str, value: ned_core::value::Value) {
    use ned_core::option::store::{SetRequest, set_now};
    use ned_core::option::{OptScope, Source};
    t.core
        .update(|cx| {
            let option = cx.editor().reg.options.id(name).expect("declared");
            let request = SetRequest {
                option,
                scope: OptScope::Frame(frame),
                value: Some(value),
                source: Source::Session,
            };
            set_now(cx, request).expect("set");
        })
        .expect("free");
}

fn two_frames(dir: &Path, park_main: bool) -> SessionDoc {
    use ned_core::server::{self, Frontend};
    use ned_core::value::Value;
    let t = session_core(dir);
    let main = t
        .core
        .read(|r| r.editor().focused_frame())
        .expect("free")
        .expect("a frame");
    let quake = t
        .core
        .update(|cx| server::open_new_frame(cx, Frontend::Gui, None))
        .expect("free")
        .expect("a display");
    set_own(&t, quake, "frame.class", Value::Str("com.local.quake".into()));
    set_own(&t, quake, "frame.opacity", Value::Int(70));
    if park_main {
        t.core.update(|cx| server::park(cx, main)).expect("free");
    }
    let capture = t.core.read(|r| record::capture(r.editor())).expect("free");
    record::finish(&t.core, capture)
}

/// The drop-down's `ned -c --terminal` starts a daemon if no instance is running.
fn restarted(daemon: bool) -> TestCore {
    let t = TestCore::new();
    t.core
        .update(|cx| {
            if daemon {
                ned_core::server::serve_as_daemon(cx);
            }
            restore::starts_in_focused_frame(cx.editor());
            restore::reopen_frames(cx.editor());
        })
        .expect("free");
    t
}

fn as_they_were(main_parked: bool) -> Vec<Seen> {
    vec![
        Seen {
            class: None,
            opacity: 100,
            windows: vec!["a.rs".to_owned(), "b.rs".to_owned()],
            tabs: 2,
            attached: !main_parked,
            parked: main_parked,
            focused: false,
        },
        Seen {
            class: Some("com.local.quake".to_owned()),
            opacity: 70,
            windows: vec!["a.rs".to_owned()],
            tabs: 1,
            attached: true,
            parked: false,
            focused: true,
        },
    ]
}

#[test]
fn ordinary_restore_reopens_both_main_frames_without_the_drop_down() {
    let mut doc = two_frames(&scratch("restore-frames"), false);
    let mut other = doc.frames[0].clone();
    other.options.clear();
    doc.frames.push(other);
    let t = TestCore::new();
    LocalSet::new()
        .block_on(&t.rt, restore::restore(&t.core, &doc))
        .expect("restored");
    let frames = seen(&t);
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|f| f.class.is_none() && f.attached));
    assert_eq!(frames.iter().map(|f| f.tabs).sum::<usize>(), 3);

    t.core
        .update(|cx| {
            let ed = cx.editor();
            let other = ed
                .frames
                .keys()
                .find(|id| Some(*id) != ed.focused_frame())
                .expect("other frame");
            tab::rename_tab(ed, other, 0, "changed").expect("rename");
        })
        .expect("free");
    let again = LocalSet::new()
        .block_on(&t.rt, restore::restore(&t.core, &doc))
        .expect("restored again");
    assert_eq!(again.tabs, 3);
    assert_eq!(seen(&t), frames);
    t.core
        .read(|r| {
            assert!(
                r.editor()
                    .frames
                    .values()
                    .flat_map(|f| f.tabs.iter())
                    .all(|tab| tab.explicit_name.as_deref() != Some("changed"))
            );
        })
        .expect("free");
}

#[test]
fn a_daemon_keeps_all_restored_layouts_parked_until_the_first_window() {
    use ned_core::server::{self, Frontend};
    let mut doc = two_frames(&scratch("daemon-restore"), false);
    doc.frames[0].options.clear();
    let t = TestCore::new();
    t.core
        .update(|cx| {
            restore::starts_in_focused_frame(cx.editor());
            server::serve_as_daemon(cx);
        })
        .expect("free");
    LocalSet::new()
        .block_on(&t.rt, restore::restore_at_start(&t.core, &doc))
        .expect("restored");
    let captured = t
        .core
        .read(|r| {
            assert!(server::attached(r.editor()).is_empty());
            record::capture(r.editor())
        })
        .expect("free");
    let saved = record::finish(&t.core, captured);
    assert_eq!(saved.frames.len(), 2);
    assert!(saved.frames.iter().all(|f| f.parked));
    t.core
        .update(|cx| server::open_frame(cx, Frontend::Gui, None))
        .expect("free")
        .expect("a display");
    let frames = seen(&t);
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|f| f.attached));
    assert_eq!(frames.iter().map(|f| f.tabs).sum::<usize>(), 3);
}

#[test]
fn a_restart_brings_every_frame_back_as_it_was() {
    let dir = scratch("restart-frames");
    let doc = two_frames(&dir, false);
    assert_eq!(doc.frames.len(), 2, "both frames are recorded");
    assert_eq!(
        doc.frames[0].options.get("frame.class"),
        Some(&serde_json::json!("com.local.quake")),
        "the focused one first"
    );
    for daemon in [true, false] {
        let t = restarted(daemon);
        let local = LocalSet::new();
        local
            .block_on(&t.rt, restore::restore(&t.core, &doc))
            .expect("restored");
        assert_eq!(seen(&t), as_they_were(false), "daemon: {daemon}");
        assert_eq!(
            opened_last(&t).as_deref(),
            Some("com.local.quake"),
            "the frame that had the focus opens last, daemon: {daemon}"
        );
    }

    let parked = two_frames(&dir, true);
    let t = restarted(true);
    LocalSet::new()
        .block_on(&t.rt, restore::restore(&t.core, &parked))
        .expect("restored");
    assert_eq!(seen(&t), as_they_were(true), "the parked frame stays parked");
}

/// Restore yields to queued frame requests before laying out the windows.
fn restore_while(
    t: &mut TestCore,
    doc: &SessionDoc,
    client: impl FnOnce(&mut ned_core::cx::Cx<'_>) -> ned_base::FrameId + Send + 'static,
) -> ned_base::FrameId {
    let asked = t.core.services().core.frame_request("test frame.new", client);
    let TestCore { core, rt, lane } = t;
    LocalSet::new().block_on(rt, async {
        let mut restoring = std::pin::pin!(restore::restore(core, doc));
        assert!(
            futures_util::poll!(&mut restoring).is_pending(),
            "the request goes first"
        );
        let Some(ned_core::runtime::ServiceMsg::Apply(request)) = lane.try_recv() else {
            panic!("the queued request");
        };
        core.update(|cx| (request.f)(cx)).expect("free");
        restoring.await.expect("restored");
        asked.await.expect("served")
    })
}

#[test]
fn a_frame_a_client_opens_meanwhile_is_the_clients() {
    use ned_core::server::{self, Frontend};
    use ned_core::view::frame::own_class;
    let dir = scratch("restart-meanwhile");
    let doc = two_frames(&dir, false);
    // Focusing the main window makes it open last, so restore assigns the parked frame
    // to the drop-down first.
    let mut main_first = doc.clone();
    main_first.frames.reverse();

    let mut t = restarted(true);
    let startup = t
        .core
        .read(|r| server::parked(r.editor()))
        .expect("free")
        .expect("parked");
    let taken = restore_while(&mut t, &main_first, |cx| {
        server::open_frame(cx, Frontend::Gui, None).expect("a display")
    });
    assert_eq!(
        taken, startup,
        "the client took the parked frame while the restore ran"
    );
    let mut main_focused = as_they_were(false);
    main_focused[0].focused = true;
    main_focused[1].focused = false;
    assert_eq!(seen(&t), main_focused);
    let (class, windows) = t
        .core
        .read(|r| {
            (
                own_class(r.editor(), taken),
                seen_frame(r.editor(), taken).windows,
            )
        })
        .expect("free");
    assert_eq!(class, None, "the client's window is a main window");
    assert_eq!(windows, ["a.rs", "b.rs"], "with the main window's tabs");

    let mut t = restarted(true);
    restore_while(&mut t, &doc, |cx| {
        let frame = server::open_new_frame(cx, Frontend::Gui, None).expect("a display");
        let ed = cx.editor();
        let option = ed.reg.options.id("frame.class").expect("declared");
        let request = ned_core::option::store::SetRequest {
            option,
            scope: ned_core::option::OptScope::Frame(frame),
            value: Some(ned_core::value::Value::Str("com.local.quake".into())),
            source: ned_core::option::Source::Session,
        };
        ned_core::option::store::set_now(cx, request).expect("set");
        frame
    });
    let quakes = seen(&t)
        .iter()
        .filter(|f| f.class.as_deref() == Some("com.local.quake"))
        .count();
    assert_eq!(quakes, 1, "the client's drop-down stands for the recorded one");
}

#[test]
fn exit_uses_the_saved_script_data_of_the_same_buffer_and_recipe() {
    use ned_core::AsyncCx;
    use ned_core::buffer::BufferSpec;
    use ned_core::registry::{OwnerClass, Registrar};
    use ned_core::session::recipe::{self, BufferRecipe, Saver};
    use ned_core::value::{ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
    use std::rc::Rc;

    struct Panel;
    impl ScriptFn for Panel {
        fn call(&self, _: &AsyncCx, _: Vec<Value>) -> Result<Value, ScriptError> {
            Ok(Value::from("saved"))
        }
        fn start(&self, _: &AsyncCx, _: Vec<Value>, _: CancelToken) -> ScriptTask {
            unreachable!()
        }
        fn origin(&self) -> SourceLoc {
            SourceLoc {
                file: "test.lua".into(),
                line: 1,
            }
        }
    }

    let t = TestCore::new();
    LocalSet::new().block_on(&t.rt, record::start(&t.core));
    let first = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("panel.lua");
            let mut reg = Registrar::new(ed, unit, OwnerClass::User);
            recipe::define(
                &mut reg,
                BufferRecipe {
                    kind: "panel".into(),
                    priority: 100,
                    claims: Rc::new(|_, b| &*b.props.kind == "panel"),
                    save: Saver::Script(Rc::new(Panel)),
                    restore: Rc::new(|_, _| Box::pin(async { unreachable!() })),
                },
            );
            ed.create_buffer(BufferSpec::scratch("original").tool("panel"))
        })
        .expect("free");
    let capture = t.core.read(|r| record::capture(r.editor())).expect("free");
    record::finish(&t.core, capture);
    t.core
        .update(|cx| {
            let ed = cx.editor();
            ed.buffers.rename(first, "renamed");
            ed.create_buffer(BufferSpec::scratch("original").tool("panel"));
        })
        .expect("free");
    exit(&t);
    let doc = t
        .core
        .services()
        .store
        .document::<SessionDoc>("session/session")
        .get();
    let panels: Vec<_> = doc.buffers.iter().filter(|b| b.kind == "panel").collect();
    assert_eq!(panels.len(), 1);
    assert_eq!(panels[0].name, "renamed");
    assert_eq!(panels[0].data, "saved");
}

#[test]
fn a_restart_during_restore_keeps_the_frames_without_saving_a_partial_session() {
    let dir = scratch("restart-during-restore");
    let doc = recorded(&dir);
    let t = with_previous(&doc, "always");
    LocalSet::new().block_on(&t.rt, async {
        let mut restoring = std::pin::pin!(record::start(&t.core));
        assert!(futures_util::poll!(&mut restoring).is_pending());
        let extra = common::update(&t, |cx| {
            ned_core::server::open_new_frame(cx, ned_core::server::Frontend::Gui, None).expect("frame")
        });
        set_own(&t, extra, "frame.opacity", ned_core::value::Value::Int(70));

        // The exit event runs before the restart asks the recorder for its fallback frames.
        exit(&t);
        let mut kept = SessionDoc::default();
        assert!(!record::save_into(&t.core, None, &mut kept).await.expect("paused"));
        assert_eq!(kept.frames.len(), 2, "restart keeps both live frames");
        assert_eq!(kept.frames[0].options["frame.opacity"], 70);
        assert!(!kept.is_empty(), "the file placeholders would normally be saved");
        let session = t
            .core
            .services()
            .store
            .document::<SessionDoc>(ned_core::session::doc::DOC);
        let mut expected = doc;
        expected.clean = true;
        expected.clean_only = true;
        assert_eq!(
            *session.get(),
            expected,
            "exit preserves the last complete session"
        );
        restoring.await;
    });
}

#[test]
fn an_unreadable_session_does_not_enable_automatic_recording() {
    let dir = scratch("unreadable");
    let file = dir.join(ned_core::session::doc::DOC).with_extension("json");
    std::fs::create_dir_all(&file).expect("block the file");
    let mut previous = serde_json::to_value(recorded(&scratch("unreadable-previous"))).expect("encode");
    previous["format"] = "ned.session".into();
    previous["version"] = 1.into();
    let previous = serde_json::to_vec(&previous).expect("encode");
    let t = TestCore::with_state(&dir);
    set_policy(&t, "always");
    LocalSet::new().block_on(&t.rt, async {
        let input = restore::before_startup_files(&t.core)
            .await
            .expect("startup visit");
        assert!(!t.core.activity().gate_open);
        let opened = dir.join("opened.txt");
        std::fs::write(&opened, "text\n").expect("a file");
        visit::find(&t.core, t.window(), &opened, &CancelToken::never())
            .await
            .expect("visited");
        drop(input);
        assert!(t.core.activity().gate_open);
        assert!(!t.core.read(|r| record::started(r.editor())).expect("free"));
        exit(&t);
        let mut kept = SessionDoc::default();
        let err = record::save_into(&t.core, None, &mut kept)
            .await
            .expect_err("cannot read the existing session");
        assert!(err.to_string().contains("Cannot read session"), "{err}");
        assert_eq!(kept.frames.len(), 1, "restart keeps the current frame");
        let err = record::restorable(&t.core)
            .await
            .expect_err("the session may still be there");
        assert!(err.to_string().contains("Cannot read session"), "{err}");
        assert!(file.is_dir());

        std::fs::remove_dir(&file).expect("unblock the file");
        std::fs::write(&file, &previous).expect("the previous session");
        let mut kept = SessionDoc::default();
        assert!(!record::save_into(&t.core, None, &mut kept).await.expect("read"));
        assert!(
            !kept.is_empty(),
            "restart has the frames of a workspace worth saving"
        );
        assert_eq!(
            std::fs::read(&file).expect("the session"),
            previous,
            "the previous session stays"
        );
        // A retry must leave the command-line file open and keep the old session for manual restore.
        record::start(&t.core).await;
        assert!(
            t.core
                .read(|r| record::previous(r.editor()).is_some())
                .expect("free")
        );
        assert_eq!(shown_files(&t), [Some(opened)]);
    });
}

#[test]
fn a_failed_first_stat_does_not_replace_a_file_read_from_disk_with_recovery_text() {
    use futures_util::future::BoxFuture;
    use ned_core::files::recover;
    use ned_platform::fs::{
        LocalVfs,
        vfs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs},
    };
    use std::{
        io,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };
    struct LateFile {
        vfs: LocalVfs,
        file: PathBuf,
        first: AtomicBool,
        error: io::ErrorKind,
    }
    impl Vfs for LateFile {
        fn lstat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.vfs.lstat(p)
        }
        fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            if p == self.file && self.first.swap(false, Ordering::SeqCst) {
                let error = self.error;
                return Box::pin(async move { Err(error.into()) });
            }
            self.vfs.stat(p)
        }
        fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.vfs.read(p)
        }
        fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.vfs.list_dir(p)
        }
        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.vfs.save(p, data, request)
        }
    }
    for error in [io::ErrorKind::Interrupted, io::ErrorKind::NotFound] {
        let dir = scratch(&format!("stat-{error:?}"));
        let doc = recorded(&dir);
        let file = dir.join("a.rs");
        let t = TestCore::with_vfs(|cpu| {
            Arc::new(LateFile {
                vfs: LocalVfs::new(cpu),
                file: file.clone(),
                first: AtomicBool::new(true),
                error,
            })
        });
        let root = t
            .core
            .update(|cx| {
                cx.editor().ext.insert(Dirs::under(&dir, "test").expect("dirs"));
                recover::root(cx.editor()).expect("state")
            })
            .expect("free");
        let pending = recover::Pending {
            name: "a.rs".into(),
            file: Some(file.clone()),
            text: ned_text::Text::from("older"),
            encoding: "UTF-8",
            bom: false,
            eol: ned_text::Eol::Lf,
            was: None,
            disk: recover::Disk::Missing,
        };
        recover::write_session(&root, &[pending], std::time::SystemTime::now()).expect("recovery");
        LocalSet::new().block_on(&t.rt, async {
            restore::restore(&t.core, &doc).await.expect("restore");
            let b = t
                .core
                .read(|r| r.editor().buffers.visiting(&file))
                .expect("free")
                .expect("visited");
            assert_eq!(t.text(b), "fn a() {}\n");
            assert_eq!(recover::sessions(&t.core).await.len(), 1);
        });
    }
}

fn file_entry(path: &Path) -> ned_core::session::doc::BufferEntry {
    ned_core::session::doc::BufferEntry {
        name: path
            .file_name()
            .expect("a file name")
            .to_string_lossy()
            .into_owned(),
        kind: "file".to_owned(),
        data: serde_json::json!({ "path": path.to_string_lossy() }),
        props: None,
    }
}

fn with_hidden_main(dir: &Path) -> (SessionDoc, PathBuf) {
    let main = dir.join("one").join("main.txt");
    std::fs::create_dir_all(main.parent().expect("one")).expect("one");
    std::fs::write(&main, "one\n".repeat(200)).expect("one/main.txt");
    let mut doc = recorded(dir);
    doc.buffers.push(file_entry(&main));
    let LayoutRecord::Leaf(w) = &mut doc.frames[0].tabs[1].layout.root else {
        panic!("the second tab has one window");
    };
    w.buffer = "main.txt".to_owned();
    w.file = Some(main.clone());
    w.view = None;
    (doc, main)
}

fn waiting_for(t: &TestCore, path: &Path) -> ned_base::BufferId {
    t.core
        .read(|r| {
            r.editor()
                .buffers
                .iter()
                .find(|(_, b)| restore::placeholder_file(b) == Some(path))
                .map(|(id, _)| id)
        })
        .expect("free")
        .expect("a placeholder")
}

#[test]
fn cancelling_a_location_jump_keeps_the_session_entry_and_its_window() {
    let (doc, path) = with_hidden_main(&scratch("cancel-location"));
    let t = TestCore::new();
    LocalSet::new().block_on(&t.rt, async {
        restore::restore(&t.core, &doc).await.expect("restored");
        let holder = waiting_for(&t, &path);
        let view = t.window();
        let before = t
            .core
            .update(|cx| {
                let ed = cx.editor();
                ed.buffers.get_mut(holder).expect("pending").props.keep = true;
                ed.views[view].buffer
            })
            .expect("free");
        let at = ned_base::FileLocation::Point { line: 2, column: 1 };
        let cancel = CancelToken::detached();
        let mut jump = Box::pin(visit::find_restored_at(&t.core, view, holder, at, &cancel));
        assert!(futures_util::poll!(jump.as_mut()).is_pending());
        t.core.services().interrupt.quit.bump();
        assert!(matches!(jump.await, Err(ned_core::CmdError::Cancelled)));
        assert!(restore::materialize(&t.core, holder).await.is_err());
        assert_eq!(waiting_for(&t, &path), holder);
        t.core
            .read(|r| {
                let ed = r.editor();
                assert_eq!(ed.views[view].buffer, before);
                let b = ed.buffers.get(holder).expect("retryable file");
                assert!(b.props.keep && restore::failed_placeholder(b));
            })
            .expect("free");
    });
}

#[test]
fn a_restored_alias_keeps_the_live_files_properties() {
    let dir = scratch("alias-props");
    let (mut doc, path) = with_hidden_main(&dir);
    let target = dir.join("a.rs");
    std::fs::remove_file(&path).expect("replace main.txt");
    if !ned_platform::test_tools::symlink_or_skip(&target, &path) {
        return;
    }
    doc.buffers.last_mut().expect("main.txt").props = Some(ned_core::session::doc::PropsRecord {
        role: "file".into(),
        kind: "file".into(),
        ..Default::default()
    });
    let t = TestCore::new();
    LocalSet::new().block_on(&t.rt, async {
        restore::restore(&t.core, &doc).await.expect("restored");
        let holder = waiting_for(&t, &path);
        let live = t
            .core
            .update(|cx| {
                let ed = cx.editor();
                let id = ed.buffers.visiting(&target).expect("a.rs");
                ed.buffers.get_mut(id).expect("live").props.kind = "draft".into();
                id
            })
            .expect("free");
        assert_eq!(restore::materialize(&t.core, holder).await.expect("alias"), live);
        t.core
            .read(|r| {
                assert_eq!(&*r.editor().buffers.get(live).expect("live").props.kind, "draft");
            })
            .expect("free");
    });
}

fn scratch_texts(t: &TestCore) -> Vec<String> {
    let ids: Vec<_> = t
        .core
        .read(|r| {
            r.editor()
                .buffers
                .iter()
                .filter(|(_, b)| b.kind == ned_core::buffer::BufferKind::Scratch)
                .map(|(id, _)| id)
                .collect()
        })
        .expect("free");
    let mut texts: Vec<String> = ids.into_iter().map(|b| t.text(b)).collect();
    texts.sort();
    texts
}

#[test]
fn each_recorded_scratch_gets_a_buffer_of_its_own() {
    let dir = scratch("two-scratches");
    let entry = |name: &str, dir: &str, text: Option<&str>| ned_core::session::doc::BufferEntry {
        name: name.to_owned(),
        kind: "scratch".to_owned(),
        data: serde_json::json!({ "dir": dir, "text": text }),
        props: None,
    };
    let elsewhere = dir.to_string_lossy();
    for (first, second, texts) in [
        // The first entry matches the startup scratch.
        (
            entry("scratch", "/", None),
            entry("scratch<2>", "/", Some("notes")),
            ["", "notes"],
        ),
        (
            entry("scratch", &elsewhere, Some("same")),
            entry("scratch<2>", &elsewhere, Some("same")),
            ["same", "same"],
        ),
        (
            entry("scratch", &elsewhere, None),
            entry("scratch<2>", &elsewhere, None),
            ["", ""],
        ),
    ] {
        let mut doc = recorded(&dir);
        doc.buffers.retain(|b| b.kind != "scratch");
        doc.buffers.extend([first, second]);
        let LayoutRecord::Split { children, .. } = &mut doc.frames[0].tabs[0].layout.root else {
            panic!("two windows");
        };
        for ((window, _), name) in children.iter_mut().zip(["scratch", "scratch<2>"]) {
            let LayoutRecord::Leaf(w) = window else {
                panic!("a window");
            };
            w.buffer = name.to_owned();
            w.file = None;
        }
        let t = TestCore::new();
        LocalSet::new()
            .block_on(&t.rt, restore::restore(&t.core, &doc))
            .expect("restored");
        assert_eq!(scratch_texts(&t), texts);
        let shown = seen(&t).remove(0).windows;
        assert_eq!(shown.len(), 2);
        assert_ne!(shown[0], shown[1], "each window shows its own");
    }
}

fn with_jumps_to_a_hidden_file(dir: &Path) -> (SessionDoc, PathBuf) {
    let (mut doc, main) = with_hidden_main(dir);
    let LayoutRecord::Leaf(w) = &mut doc.frames[0].tabs[1].layout.root else {
        panic!("the second tab has one window");
    };
    w.buffer = "scratch".to_owned();
    w.file = None;
    doc.frames[0].tabs[0].jumps = vec![
        JumpRecord {
            back: vec![
                JumpPlace("main.txt".to_owned(), 500, None),
                JumpPlace("main.txt".to_owned(), 300, Some(0)),
            ],
            forward: Vec::new(),
        },
        JumpRecord::default(),
    ];
    (doc, main)
}

#[test]
fn a_jump_back_to_a_waiting_file_lands_on_the_recorded_place() {
    use ned_core::view::jumps;
    for loaded_first in [false, true] {
        let dir = scratch(&format!("waiting-jump-{loaded_first}"));
        let (doc, main) = with_jumps_to_a_hidden_file(&dir);
        let t = TestCore::new();
        LocalSet::new().block_on(&t.rt, async {
            restore::restore(&t.core, &doc).await.expect("restored");
            let holder = waiting_for(&t, &main);
            let view = t.window();
            let head = || {
                t.core
                    .read(|r| r.editor().views[view].sels.primary().head)
                    .expect("free")
            };
            let step = |forward| {
                t.core
                    .update(|cx| jumps::step(cx.editor(), view, forward))
                    .expect("free")
            };
            if loaded_first {
                visit::find_noselect(&t.core, &main, &CancelToken::detached())
                    .await
                    .expect("visited");
                step(false).expect("back");
            } else {
                step(false).expect("back");
                restore::materialize(&t.core, holder).await.expect("loaded");
            }
            let shown = t.core.read(|r| r.editor().buffers.visiting(&main)).expect("free");
            assert_eq!(
                t.core.read(|r| r.editor().views[view].buffer).ok(),
                shown,
                "main.txt is in the window"
            );
            assert_eq!(head(), 500, "loaded first: {loaded_first}");
            t.core
                .update(|cx| jumps::step_lookup(cx.editor(), view, false))
                .expect("free")
                .expect("the older lookup survived the file load");
            assert_eq!(head(), 300);
            step(true).expect("forward again");
            assert_eq!(head(), 500);
        });
    }
}

#[derive(Default)]
struct Lookup {
    started: tokio::sync::Notify,
    ready: tokio::sync::Notify,
    made: std::cell::Cell<usize>,
}

fn slow_recipe(t: &TestCore) -> (std::rc::Rc<Lookup>, ned_core::session::doc::BufferEntry) {
    use std::rc::Rc;

    use ned_core::buffer::{BufferKind, BufferSpec};
    use ned_core::registry::{OwnerClass, Registrar};
    use ned_core::session::recipe::{self, BufferRecipe, Saver};
    let lookup = Rc::new(Lookup::default());
    let slow = Rc::clone(&lookup);
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("slow");
            recipe::define(
                &mut Registrar::new(ed, unit, OwnerClass::User),
                BufferRecipe {
                    kind: "slow".into(),
                    priority: 0,
                    claims: Rc::new(|_, b| &*b.props.kind == "slow"),
                    save: Saver::Rust(Rc::new(|_, _| Some(serde_json::json!({})))),
                    restore: Rc::new(move |core, _| {
                        let slow = Rc::clone(&slow);
                        Box::pin(async move {
                            slow.started.notify_one();
                            slow.ready.notified().await;
                            core.update(|cx| {
                                slow.made.set(slow.made.get() + 1);
                                Ok(cx
                                    .editor()
                                    .create_buffer(BufferSpec::new("slow", BufferKind::Special).tool("slow")))
                            })
                            .map_err(|err| err.to_string())?
                        })
                    }),
                },
            );
        })
        .expect("free");
    let entry = ned_core::session::doc::BufferEntry {
        name: "slow".to_owned(),
        kind: "slow".to_owned(),
        data: serde_json::json!({}),
        props: None,
    };
    (lookup, entry)
}

fn showing(dir: &Path, entry: ned_core::session::doc::BufferEntry) -> SessionDoc {
    let mut doc = recorded(dir);
    let LayoutRecord::Split { children, .. } = &mut doc.frames[0].tabs[0].layout.root else {
        panic!("two windows");
    };
    let LayoutRecord::Leaf(w) = &mut children[0].0 else {
        panic!("a window");
    };
    w.buffer.clone_from(&entry.name);
    w.file = None;
    doc.buffers.push(entry);
    doc
}

#[test]
fn a_restore_that_is_dropped_leaves_buffers_that_can_be_tried_again() {
    let dir = scratch("dropped-restore");
    let t = TestCore::new();
    let (lookup, entry) = slow_recipe(&t);
    let doc = showing(&dir, entry);
    LocalSet::new().block_on(&t.rt, async {
        let mut waiter = Box::pin(async {
            let holder = t
                .core
                .read(|r| r.editor().buffers.by_name("slow").expect("its placeholder"))
                .expect("free");
            restore::materialize(&t.core, holder).await
        });
        {
            let mut restoring = Box::pin(restore::restore(&t.core, &doc));
            tokio::select! {
                () = lookup.started.notified() => {}
                _ = &mut restoring => panic!("the lookup must wait"),
            }
            assert!(futures_util::poll!(waiter.as_mut()).is_pending());
        }
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("whoever waits for the buffer hears that it stopped")
            .expect_err("stopped");
        assert!(stopped.to_string().contains("stopped"), "{stopped}");
        let holder = t
            .core
            .read(|r| {
                let ed = r.editor();
                let holder = ed.buffers.by_name("slow").expect("its placeholder");
                let buffer = ed.buffers.get(holder).expect("live");
                assert!(restore::failed_placeholder(buffer));
                holder
            })
            .expect("free");
        assert!(
            t.text(holder).contains("Could not restore slow"),
            "{}",
            t.text(holder)
        );
        lookup.ready.notify_one();
        restore::restore(&t.core, &doc).await.expect("restored");
        assert_eq!(lookup.made.get(), 1);
    });
}

#[test]
fn a_placeholder_killed_while_its_buffer_is_made_stays_gone() {
    let dir = scratch("killed-restore");
    let t = TestCore::new();
    let (lookup, entry) = slow_recipe(&t);
    let doc = showing(&dir, entry);
    LocalSet::new().block_on(&t.rt, async {
        let mut restoring = Box::pin(restore::restore(&t.core, &doc));
        tokio::select! {
            () = lookup.started.notified() => {}
            _ = &mut restoring => panic!("the lookup must wait"),
        }
        // The lookup ends in the same turn as the kill.
        lookup.ready.notify_one();
        t.core
            .update(|cx| {
                let ed = cx.editor();
                let holder = ed.buffers.by_name("slow").expect("its placeholder");
                ed.kill_buffer(holder);
            })
            .expect("free");
        tokio::time::timeout(std::time::Duration::from_secs(5), restoring)
            .await
            .expect("the restore ends")
            .expect("restored");
        assert_eq!(
            lookup.made.get(),
            0,
            "nothing starts for a buffer the user killed"
        );
        let names = real_and_waiting(&t).0;
        assert!(!names.contains(&"slow".to_owned()), "{names:?}");
    });
}

#[test]
fn an_exit_stops_a_restore_before_it_can_start_a_program() {
    let dir = scratch("exit-during-restore");
    let t = TestCore::new();
    let (lookup, entry) = slow_recipe(&t);
    let doc = showing(&dir, entry);
    LocalSet::new().block_on(&t.rt, async {
        let mut restoring = Box::pin(restore::restore(&t.core, &doc));
        tokio::select! {
            () = lookup.started.notified() => {}
            _ = &mut restoring => panic!("the lookup must wait"),
        }
        t.core.update(ned_core::server::decide_end).expect("free");
        lookup.ready.notify_one();
        let _ = restoring.await;
        assert_eq!(lookup.made.get(), 0);
    });
}

/// The recorder captures the workspace before waiting for an I/O worker, so exit can overtake it.
#[test]
fn a_recording_from_before_the_exit_does_not_replace_the_exits_session() {
    use ned_core::session::doc::DOC;
    let dir = scratch("late-recording");
    let state = scratch("late-recording-state");
    let t = TestCore::with_state(&state);
    let file = |name: &str| {
        let path = dir.join(name);
        std::fs::write(&path, "text\n").expect("a file");
        path
    };
    let (early, late) = (file("early.txt"), file("late.txt"));
    LocalSet::new().block_on(&t.rt, async {
        let cancel = CancelToken::detached();
        visit::find_noselect(&t.core, &early, &cancel)
            .await
            .expect("early.txt");
        record::start(&t.core).await;
        let (resume, blocked) = std::sync::mpsc::channel::<()>();
        let worker = t
            .core
            .services()
            .cpu
            .run(ned_base::Prio::Io, CancelToken::never(), move |_| {
                let _ = blocked.recv();
            });
        let mut recording = Box::pin(record::save_now(&t.core, None));
        assert!(futures_util::poll!(recording.as_mut()).is_pending());
        t.core
            .update(|cx| {
                let ed = cx.editor();
                let b = ed.buffers.visiting(&early).expect("early.txt");
                ed.buffers
                    .get_mut(b)
                    .expect("live")
                    .file
                    .as_mut()
                    .expect("its file")
                    .path = late.clone();
            })
            .expect("free");
        t.core.update(ned_core::server::decide_end).expect("free");
        exit(&t);
        resume.send(()).expect("the worker waits");
        let _ = worker.await;
        assert!(!recording.await.expect("superseded"));
        assert!(!record::save_now(&t.core, None).await.expect("a timer after exit"));
        t.core
            .services()
            .store
            .flush(std::time::Duration::from_secs(10))
            .await;
    });
    let next = TestCore::with_state(&state);
    let found = next
        .rt
        .block_on(next.core.services().store.document::<SessionDoc>(DOC).read())
        .expect("the session");
    let paths: Vec<_> = found
        .buffers
        .iter()
        .filter_map(|b| b.data.get("path").and_then(|p| p.as_str()).map(PathBuf::from))
        .collect();
    assert_eq!(
        paths,
        [late],
        "the exit's session, with what changed after the recording's capture"
    );
    assert!(found.clean);
}
