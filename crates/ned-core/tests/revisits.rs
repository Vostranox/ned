// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! With the watch hub inert, a visit must detect disk changes on its own.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread writes the files the core reads, outside the core"
)]

mod common;

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::TestCore;
use futures_util::future::BoxFuture;
use ned_base::{BufferId, CallerId, CancelToken};
use ned_core::edit::commit::{redo_buffer, undo_buffer};
use ned_core::edit_session::{EditEnd, Placement, session_of, wait_at};
use ned_core::editor::Editor;
use ned_core::files::revert::{RevertOpts, revert};
use ned_core::files::save::save;
use ned_core::files::sync::{self, Checked};
use ned_core::files::visit;
use ned_core::prompt::{buffer, notify};
use ned_core::runtime::{CoreLoop, PublishedViews, service_lane};
use ned_display::{InputSender, input_lane};
use ned_platform::fs::{Bytes, DirEntry, LocalVfs, SaveRequest, SavedFile, Stat, Vfs};
use ned_platform::test_tools::{Scratch, symlink_or_skip};
use ned_text::{Decoration, Gravity, SelectionSet};
use tokio::task::LocalSet;

struct Fixture {
    t: TestCore,
    local: LocalSet,
    _ui: InputSender,
    dir: Scratch,
    fail_resolution: Arc<AtomicBool>,
}

/// A host rooted in a local directory, without watches, file IDs or precise timestamps.
struct Host {
    inner: LocalVfs,
    root: PathBuf,
    fail_resolution: Arc<AtomicBool>,
}

const HOST: &str = "/ssh:host:";

impl Host {
    fn local(&self, p: &Path) -> PathBuf {
        match p.strip_prefix(HOST) {
            Ok(name) => self.root.join(name),
            Err(_) => p.to_path_buf(),
        }
    }
}

impl Vfs for Host {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.inner.read(&self.local(p))
    }

    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        let stat = self.inner.stat(&self.local(p));
        if !p.starts_with(HOST) {
            return stat;
        }
        Box::pin(async move {
            let mut stat = stat.await?;
            stat.id = None;
            stat.mtime = Some(std::time::SystemTime::UNIX_EPOCH);
            Ok(stat)
        })
    }

    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        if p.ends_with("current") && self.fail_resolution.swap(false, Ordering::SeqCst) {
            return Box::pin(async { Err(io::ErrorKind::Interrupted.into()) });
        }
        let real = self.inner.canonicalize(&self.local(p));
        if !p.starts_with(HOST) {
            return real;
        }
        let root = self.inner.canonicalize(&self.root);
        Box::pin(async move {
            let (real, root) = (real.await?, root.await?);
            let name = real.strip_prefix(&root).map_err(io::Error::other)?;
            Ok(Path::new(HOST).join(name))
        })
    }

    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.inner.list_dir(&self.local(p))
    }

    fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.inner.save(&self.local(p), data, request)
    }
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let dir = Scratch::new(name).expect("a scratch directory");
        let root = dir.to_path_buf();
        let fail_resolution = Arc::new(AtomicBool::new(false));
        let mut t = TestCore::with_vfs(|cpu| {
            Arc::new(Host {
                inner: LocalVfs::new(cpu),
                root,
                fail_resolution: Arc::clone(&fail_resolution),
            })
        });
        let lane = std::mem::replace(&mut t.lane, service_lane().1);
        let (ui, input) = input_lane();
        let local = LocalSet::new();
        local.spawn_local(CoreLoop::new(t.core.clone(), input, lane, PublishedViews::default()).run());
        Fixture {
            t,
            local,
            _ui: ui,
            dir,
            fail_resolution,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, text).expect("the file is written");
        path
    }

    fn disk(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).expect("the file reads")
    }

    fn run<T>(&self, fut: impl Future<Output = T>) -> T {
        self.local.block_on(&self.t.rt, fut)
    }

    fn read<T>(&self, f: impl FnOnce(&Editor) -> T) -> T {
        self.t.core.read(|r| f(r.editor())).expect("the editor is free")
    }

    fn update<T>(&self, f: impl FnOnce(&mut ned_core::cx::Cx<'_>) -> T) -> T {
        self.t.core.update(f).expect("the editor is free")
    }

    fn find(&self, path: &Path) -> BufferId {
        let view = self.t.window();
        self.run(visit::find(&self.t.core, view, path, &CancelToken::never()))
            .expect("the visit works")
    }

    fn noselect(&self, path: &Path) -> BufferId {
        self.run(visit::find_noselect(&self.t.core, path, &CancelToken::never()))
            .expect("the visit works")
    }

    fn check(&self, b: BufferId) -> Checked {
        self.run(sync::check(&self.t.core, b)).expect("checked")
    }

    fn show(&self, b: BufferId) {
        let view = self.t.window();
        self.update(|cx| cx.editor().show_buffer(view, b));
    }

    fn text(&self, b: BufferId) -> String {
        self.t.text(b)
    }

    fn insert(&self, b: BufferId, at: usize, text: &str) {
        self.update(|cx| cx.edit(b).expect("writable").insert(at, text).expect("inside"));
    }

    fn put_point(&self, at: usize) {
        let view = self.t.window();
        self.update(|cx| cx.editor().views[view].sels = SelectionSet::new(at));
    }

    fn point(&self) -> usize {
        let view = self.t.window();
        self.read(|ed| ed.views[view].sels.primary().head)
    }

    fn visited_path(&self, b: BufferId) -> PathBuf {
        self.read(|ed| {
            ed.buffers
                .get(b)
                .expect("open")
                .file
                .as_ref()
                .expect("a file")
                .path
                .clone()
        })
    }

    fn canonical(&self, b: BufferId) -> Option<PathBuf> {
        self.read(|ed| ed.buffers.get(b)?.file.as_ref()?.canonical.clone())
    }

    fn answer_yes(&self) {
        self.update(|cx| {
            let id = common::innermost(cx.editor()).expect("the draft question");
            buffer::accept(cx, id, ned_core::command::ArgValue::Bool(true));
        });
    }
}

#[test]
fn a_session_asks_about_a_conflicting_draft_even_through_an_alias() {
    for (placement, alias) in [
        (Placement::Selected, false),
        (Placement::Selected, true),
        (Placement::Aside, true),
    ] {
        session_question(placement, alias);
    }
}

fn session_question(placement: Placement, alias: bool) {
    let f = Fixture::new(if alias {
        "session-alias"
    } else {
        "session-conflict"
    });
    let path = f.write("COMMIT_EDITMSG", "first\n");
    let b = f.find(&path);
    f.insert(b, 0, "draft ");
    f.write("COMMIT_EDITMSG", "the next template\n");
    assert_eq!(f.check(b), Checked::Conflict);
    let name = if alias {
        let link = f.path("message");
        if !symlink_or_skip(&path, &link) {
            return;
        }
        link
    } else {
        path
    };
    let leaving = CancelToken::detached();
    f.run(async {
        let mut session = std::pin::pin!(wait_at(
            &f.t.core,
            name.clone(),
            CallerId::default(),
            None,
            placement,
            &leaving,
        ));
        let question = || async {
            while !f.read(|ed| {
                assert!(session_of(ed, b).is_none(), "the draft has no answer yet");
                match placement {
                    Placement::Selected | Placement::Opened => common::innermost(ed).is_some(),
                    Placement::Aside => !notify::shown(ed).is_empty(),
                }
            }) {
                tokio::task::yield_now().await;
            }
        };
        for round in 0..2 {
            tokio::select! {
                result = &mut session => panic!("the session ended: {result:?}"),
                asked = tokio::time::timeout(Duration::from_secs(5), question()) => {
                    asked.expect("the session asks before it uses or drops the old draft");
                }
            }
            if round == 1 || placement == Placement::Aside {
                break;
            }
            f.write("COMMIT_EDITMSG", "another template\n");
            assert_eq!(
                sync::check(&f.t.core, b).await.expect("checked"),
                Checked::Conflict
            );
            f.answer_yes();
        }
        if alias && placement == Placement::Selected {
            // Even a fresh answer cannot discard a different file's draft.
            std::fs::remove_file(&name).expect("unlink");
            assert!(symlink_or_skip(f.write("other", "other\n"), &name));
            f.answer_yes();
            let result = tokio::time::timeout(Duration::from_secs(5), session)
                .await
                .expect("the session stops");
            assert!(matches!(result, Ok(EditEnd::Cancelled)));
        } else {
            leaving.cancel();
            assert!(session.await.is_err());
        }
    });
    assert_eq!(f.text(b), "draft first\n", "the draft survives");
}

#[test]
fn a_conflict_found_through_an_alias_does_not_allow_an_automatic_save() {
    let f = Fixture::new("alias-conflict");
    let path = f.write("target", "row\noriginal\n");
    let link = f.path("link");
    if !symlink_or_skip(&path, &link) {
        return;
    }
    let b = f.find(&link);
    f.insert(b, 4, "draft ");
    f.write("target", "row\nexternal change\n");
    let path = f.canonical(b).expect("target");
    assert_eq!(f.noselect(&path), b);
    assert!(f.read(|ed| sync::state(ed, b).expect("sync").conflict().is_some()));
    f.insert(b, 0, "edited ");
    assert!(f.run(save(&f.t.core, b, &CancelToken::never())).is_err());
    assert_eq!(f.disk("target"), "row\nexternal change\n");
    assert_eq!(f.text(b), "edited row\ndraft original\n");
}

#[test]
fn a_rotated_file_opens_apart_from_its_replacement() {
    let f = Fixture::new("rotated");
    let log = f.write("log", "old\n");
    let old = f.path("log.old");
    let b = f.find(&log);
    std::fs::rename(&log, &old).expect("rotated");
    f.write("log", "new\n");
    let rotated = f.find(&old);
    assert_ne!(rotated, b, "log is another file now");
    assert_eq!(f.visited_path(rotated), old);
    assert_eq!(f.visited_path(b), log);
    f.insert(rotated, 0, "edited ");
    f.run(save(&f.t.core, rotated, &CancelToken::never()))
        .expect("saved");
    assert_eq!(f.disk("log.old"), "edited old\n");
    assert_eq!(f.disk("log"), "new\n");
}

#[test]
fn a_link_on_a_host_follows_what_it_names_now() {
    let f = Fixture::new("host-link");
    f.write("a", "a\n");
    f.write("b", "b\n");
    let link = f.path("current");
    if !symlink_or_skip(Path::new("a"), &link) {
        return;
    }
    let remote = |name: &str| Path::new(HOST).join(name);
    let linked = f.find(&remote("current"));
    std::fs::remove_file(&link).expect("the link goes");
    assert!(symlink_or_skip(Path::new("b"), &link));
    // Both targets have the same stat. Visiting the cached name has to verify the link.
    let old = f.noselect(&remote("a"));
    assert_ne!(old, linked);
    assert_eq!(f.text(old), "a\n");
    assert_eq!(f.text(linked), "b\n");
    assert_eq!(f.noselect(&remote("current")), linked);
    assert_eq!(f.find(&remote("b")), linked);
    std::fs::remove_file(&link).expect("the link goes");
    // The check an earlier visit queued may have told of the deletion already.
    f.check(linked);
    assert_ne!(f.find(&remote("b")), linked);
}

#[test]
fn a_second_link_does_not_merge_with_an_old_remote_target() {
    let f = Fixture::new("host-second-link");
    f.write("a", "one\n");
    f.write("b", "two\n");
    let link = f.path("current");
    if !symlink_or_skip("a", &link) || !symlink_or_skip("a", f.path("other")) {
        return;
    }
    let first = f.find(&Path::new(HOST).join("current"));
    std::fs::remove_file(&link).expect("the link goes");
    assert!(symlink_or_skip("b", &link));
    let second = f.noselect(&Path::new(HOST).join("other"));
    assert_ne!(first, second);
    assert_eq!(f.text(second), "one\n");
}

#[test]
fn a_failed_remote_resolution_forgets_the_old_target_and_retries() {
    let f = Fixture::new("host-resolve");
    f.write("a", "one\n");
    f.write("b", "new target\n");
    let link = f.path("current");
    if !symlink_or_skip("a", &link) {
        return;
    }
    let remote = |name: &str| Path::new(HOST).join(name);
    let b = f.find(&remote("current"));
    assert_eq!(f.canonical(b), Some(remote("a")));
    std::fs::remove_file(&link).expect("the link goes");
    assert!(symlink_or_skip("b", &link));
    f.fail_resolution.store(true, Ordering::SeqCst);
    assert_eq!(f.check(b), Checked::Reloaded);
    assert_eq!(f.text(b), "new target\n");
    assert_eq!(f.canonical(b), None);
    assert_eq!(f.check(b), Checked::Unchanged);
    assert_eq!(f.canonical(b), Some(remote("b")));
    assert_ne!(f.noselect(&remote("a")), b);
}

#[test]
fn a_deleted_link_gives_its_target_up() {
    let f = Fixture::new("unlinked");
    let target = f.write("target", "text\n");
    let link = f.path("link");
    if !symlink_or_skip(Path::new("target"), &link) {
        return;
    }
    let linked = f.find(&link);
    std::fs::remove_file(&link).expect("the link goes");
    assert_eq!(f.check(linked), Checked::Deleted);
    assert_eq!(f.canonical(linked), None);
    let direct = f.find(&target);
    assert_ne!(direct, linked);
    f.insert(direct, 0, "edited ");
    f.run(save(&f.t.core, direct, &CancelToken::never()))
        .expect("saved");
    assert_eq!(f.disk("target"), "edited text\n");
}

#[test]
fn undoing_a_hidden_buffers_reload_keeps_point() {
    let f = Fixture::new("hidden-undo");
    let path = f.write("a.txt", "one\ntwo\nthree\n");
    let b = f.find(&path);
    f.put_point(10);
    let scratch = f.t.scratch();
    f.show(scratch);
    f.write("a.txt", "longer one\ntwo\nthree\n");
    assert_eq!(f.check(b), Checked::Reloaded);
    f.show(b);
    assert_eq!(f.point(), 17);
    let view = f.t.window();
    f.update(|cx| undo_buffer(cx, view)).expect("undone");
    assert_eq!((f.text(b).as_str(), f.point()), ("one\ntwo\nthree\n", 10));
    f.put_point(0);
    f.update(|cx| redo_buffer(cx, view)).expect("redone");
    assert_eq!(f.point(), 17, "redo returns to where the reload left point");
}

#[test]
fn a_bulk_reload_keeps_positions_and_folds_in_unchanged_lines() {
    let f = Fixture::new("bulk-marks");
    let old: String = (0..5000)
        .map(|i| format!("old {i}\nheading {i}\n  detail {i}\n"))
        .collect();
    let new = old.replace("old ", "longer ");
    let path = f.write("a.txt", &old);
    let b = f.find(&path);
    let at = |text: &str, what: &str| text.find(what).expect("the line");
    let lines = |text: &str| {
        [0, 1500, 4999].map(|i| {
            let detail = at(text, &format!("  detail {i}\n"));
            (
                at(text, &format!("heading {i}\n")) + 3,
                detail..detail + format!("  detail {i}").len(),
            )
        })
    };
    let marks = f.update(|cx| {
        let ed = cx.editor();
        let ns = ned_core::decor::namespace(ed, "test-folds");
        ed.flush(b);
        let derived = ed.buffers.get_mut(b).expect("the file").derived();
        lines(&old).map(|(jump, fold)| {
            (
                derived.anchors.create(jump, Gravity::Left),
                derived
                    .decor
                    .add(ns, Decoration::highlight(fold, ned_base::FaceId(0))),
            )
        })
    });
    let now = |f: &Fixture| {
        f.read(|ed| {
            let buffer = ed.buffers.get(b).expect("open");
            marks.map(|(jump, fold)| {
                (
                    buffer.anchors().pos(jump),
                    buffer.decor().get(fold).map(|(range, ..)| range),
                )
            })
        })
    };
    f.write("a.txt", &new);
    f.run(async {
        revert(&f.t.core, b, RevertOpts::default(), &CancelToken::never())
            .await
            .expect("reverted");
    });
    assert_eq!(f.text(b), new);
    assert_eq!(now(&f), lines(&new).map(|(jump, fold)| (Some(jump), Some(fold))));
}
