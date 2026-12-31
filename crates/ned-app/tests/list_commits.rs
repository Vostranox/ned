// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use ned_app::assemble::ServiceOverrides;
use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{BufferId, CancelToken};
use ned_core::files::save::{save_as, write_path};
use ned_core::files::{sync, visit};
use ned_core::prompt::Asker;
use ned_core::redisplay::modeline::RUNNING_SHOWN_AFTER;
use ned_lua::Vm;
use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};
use tokio::sync::Notify;

const LIMIT: Duration = Duration::from_secs(20);

#[derive(PartialEq)]
enum Access {
    Read,
    Writable,
}

#[derive(Default)]
struct Gate {
    /// The operation, the file's name and the number of calls to let through first.
    armed: Mutex<Option<(Access, &'static str, usize)>>,
    entered: AtomicBool,
    release: Notify,
}

impl Gate {
    fn hold(&self, name: &'static str, after: usize) {
        *self.armed.lock().expect("gate") = Some((Access::Writable, name, after));
    }

    fn holds(&self, access: Access, path: &Path) -> bool {
        let mut armed = self.armed.lock().expect("gate");
        match &mut *armed {
            Some((op, held, 0)) if *op == access && path.ends_with(*held) => {
                *armed = None;
                true
            }
            Some((op, held, after)) if *op == access && path.ends_with(*held) => {
                *after -= 1;
                false
            }
            _ => false,
        }
    }

    fn wait<'a, T: Send + 'a>(&'a self, op: Access, path: &Path, task: BoxFuture<'a, T>) -> BoxFuture<'a, T> {
        if !self.holds(op, path) {
            return task;
        }
        Box::pin(async move {
            self.entered.store(true, Ordering::SeqCst);
            self.release.notified().await;
            task.await
        })
    }
}

struct SlowDisk(Arc<dyn Vfs>, Arc<Gate>);

impl Vfs for SlowDisk {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.1.wait(Access::Read, p, self.0.read(p))
    }

    fn read_at(&self, p: &Path, offset: u64, len: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        self.0.read_at(p, offset, len)
    }

    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        self.0.stat(p)
    }

    fn lstat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        self.0.lstat(p)
    }

    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        self.0.canonicalize(p)
    }

    fn writable(&self, p: &Path) -> BoxFuture<'_, io::Result<bool>> {
        self.1.wait(Access::Writable, p, self.0.writable(p))
    }

    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.0.list_dir(p)
    }

    fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.0.create_dir_all(p)
    }

    fn save(&self, p: &Path, data: Bytes, m: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.0.save(p, data, m)
    }

    fn write_exclusive(&self, p: &Path, data: Bytes, mode: Option<u32>) -> BoxFuture<'_, io::Result<()>> {
        self.0.write_exclusive(p, data, mode)
    }
}

fn editor() -> (Harness, Arc<Gate>) {
    let gate = Arc::new(Gate::default());
    let held = Arc::clone(&gate);
    let h = Harness::new(HarnessOpts {
        files: ["a.txt", "b.txt"]
            .map(|name| (name.into(), "one\ntwo\n".into()))
            .into(),
        services: ServiceOverrides {
            vfs: Some(Arc::new(move |inner| {
                Arc::new(SlowDisk(inner, Arc::clone(&held)))
            })),
            ..ServiceOverrides::default()
        },
        ..HarnessOpts::default()
    })
    .expect("a harness");
    (h, gate)
}

fn lua(h: &mut Harness, code: &str) {
    let code = code.to_owned();
    h.run("test.lua", |core| async move {
        Vm::of(&core).expect("a VM").eval(&core, "test.lua", &code)
    })
    .expect("the script finished")
    .expect("the script ran");
}

fn open(h: &mut Harness, name: &str) -> BufferId {
    let path = h.path(name);
    let b = h
        .run("test.open", |core| async move {
            visit::find_noselect(&core, &path, &CancelToken::detached()).await
        })
        .expect("read")
        .expect("opened");
    h.settle();
    b
}

fn visiting(h: &Harness, name: &str) -> Option<BufferId> {
    let path = h.path(name);
    h.core()
        .read(|r| r.editor().buffers.visiting(&path))
        .expect("free")
}

fn disk(h: &Harness, name: &str) -> String {
    h.fixture().read(name).expect("the file")
}

/// The text of `b`, and whether it is modified and has an unresolved conflict.
fn state(h: &Harness, b: BufferId) -> (String, bool, bool) {
    h.core()
        .read(|r| {
            let b = r.editor().buffers.get(b).expect("open");
            let conflict = b
                .ext
                .get::<sync::FileSync>()
                .is_some_and(|sync| sync.conflict().is_some());
            (b.text().rope().to_string(), b.modified(), conflict)
        })
        .expect("free")
}

fn changed_outside(h: &mut Harness, b: BufferId, name: &str, text: &str) {
    h.fixture().write(name, text).expect("another writer");
    h.run("test.report", |core| async move { sync::check(&core, b).await })
        .expect("checked")
        .expect("read");
}

fn edit_grep(h: &mut Harness) {
    lua(
        h,
        r#"
        ned.picker.define {
          name = "grep", prompt = "Rg: ", sort = "store",
          source = ned.source.static { name = "grep", category = "location", items = {
            { text = "a.txt:1:one", group = "a.txt" }, { text = "b.txt:1:one", group = "b.txt" },
          } },
        }
        ned.command.define("test.rg", { doc = "Search.", run = function() ned.picker.open("grep") end })
        ned.keymap.set("global", "<f5>", "test.rg")
        ned.keymap.set("prompt", "M-a", "prompt.export")
    "#,
    );
    h.keys("<f5>").type_text("one").keys("M-a").settle();
    h.keys("e").settle();
}

fn edit_lines(h: &mut Harness) {
    open(h, "a.txt");
    open(h, "b.txt");
    lua(
        h,
        r#"
        local list = ned.list.create {
          name = "lines", mode = "results", text = "      1:one\n      1:one\n",
        }
        ned.list.items(list):set {
          { from = 0, to = 11, target = { buffer = ned.buffer.get("a.txt"), line = 1 } },
          { from = 12, to = 23, target = { buffer = ned.buffer.get("b.txt"), line = 1 } },
        }
        ned.list.show(list, "here")
    "#,
    );
    h.settle();
    h.keys("e").settle();
}

fn type_in_row(h: &mut Harness, nth: usize, text: &str) {
    lua(
        h,
        &format!(
            r#"
            local text, at = ned.buffer.current():text(), 0
            for _ = 1, {nth} do at = text:find("1:", at + 1, true) end
            ned.view.current():set_selections({{ at + 1 }})
        "#
        ),
    );
    h.type_text(text).settle();
}

fn commit_until_held(h: &mut Harness, gate: &Gate) {
    h.keys("C-c C-c");
    h.wait_for(|_| gate.entered.load(Ordering::SeqCst), LIMIT)
        .expect("the commit waits for the disk");
}

fn release(h: &mut Harness, gate: &Gate) {
    gate.release.notify_one();
    h.settle();
}

/// Wait for the input gate to release the commit before sending quit.
fn interrupt(h: &mut Harness) {
    h.advance(RUNNING_SHOWN_AFTER + Duration::from_millis(50));
    h.interrupt();
    h.advance(Duration::ZERO);
}

#[test]
fn a_late_schema_read_cannot_mark_a_newer_setting_unsaved() {
    let (mut h, gate) = editor();
    h.keys("M-x settings.change RET frame.opacity RET 80 RET")
        .settle();
    *gate.armed.lock().expect("gate") = Some((Access::Read, "settings.schema.json", 0));
    h.keys("M-x settings.save RET y");
    h.wait_for(|_| gate.entered.load(Ordering::SeqCst), LIMIT)
        .expect("the first settings write has finished");
    h.advance(RUNNING_SHOWN_AFTER + Duration::from_millis(50));
    h.keys("M-x settings.change RET frame.opacity RET 70 RET");
    h.keys("M-x settings.save RET y");
    h.wait_for(
        |h| h.echo().is_some_and(|s| s.starts_with("Saved 1 setting to ")),
        LIMIT,
    )
    .expect("the second save finishes while the first reads the schema");
    release(&mut h, &gate);
    h.keys("M-x settings.save RET").settle();
    assert_eq!(h.echo().as_deref(), Some("No unsaved settings"));
}

#[test]
fn a_grep_commit_keeps_a_change_reported_while_it_saves_another_file() {
    let (mut h, gate) = editor();
    let (a, b) = (open(&mut h, "a.txt"), open(&mut h, "b.txt"));
    edit_grep(&mut h);
    type_in_row(&mut h, 1, "X");
    type_in_row(&mut h, 2, "Y");
    // Let the commit's check pass and block the save's check.
    gate.hold("a.txt", 1);
    commit_until_held(&mut h, &gate);
    changed_outside(&mut h, b, "b.txt", "one\ntheirs\n");
    release(&mut h, &gate);
    assert_eq!(disk(&h, "a.txt"), "Xone\ntwo\n");
    assert_eq!(state(&h, a), ("Xone\ntwo\n".into(), false, false));
    assert_eq!(
        disk(&h, "b.txt"),
        "one\ntheirs\n",
        "the other program's change stays"
    );
    assert_eq!(state(&h, b), ("Yone\ntwo\n".into(), true, true));
    let messages = h.buffer("Messages");
    assert!(messages.contains("Applied 2 edits, 1 not saved"), "{messages}");
}

#[test]
fn a_lines_commit_keeps_a_change_on_disk_the_buffer_has_not_taken() {
    let (mut h, _) = editor();
    edit_lines(&mut h);
    type_in_row(&mut h, 1, "X");
    type_in_row(&mut h, 2, "Y");
    let b = visiting(&h, "b.txt").expect("open");
    changed_outside(&mut h, b, "b.txt", "one\ntheirs\n");
    h.keys("C-c C-c").settle();
    assert_eq!(disk(&h, "a.txt"), "Xone\ntwo\n");
    assert_eq!(
        disk(&h, "b.txt"),
        "one\ntheirs\n",
        "the other program's change stays"
    );
    assert_eq!(state(&h, b), ("Yone\ntwo\n".into(), true, true));
    let messages = h.buffer("Messages");
    assert!(messages.contains("Applied 2 edits, 1 not saved"), "{messages}");
}

#[test]
fn interrupting_a_grep_commit_that_opens_its_files_changes_none() {
    let (mut h, gate) = editor();
    edit_grep(&mut h);
    type_in_row(&mut h, 1, "X");
    type_in_row(&mut h, 2, "Y");
    gate.hold("b.txt", 0);
    commit_until_held(&mut h, &gate);
    interrupt(&mut h);
    release(&mut h, &gate);
    for name in ["a.txt", "b.txt"] {
        assert_eq!(disk(&h, name), "one\ntwo\n", "{name}");
        assert!(visiting(&h, name).is_none(), "{name} is closed again");
    }
    let messages = h.buffer("Messages");
    assert!(messages.contains("Applied 0 edits, 2 refused"), "{messages}");
}

#[test]
fn interrupting_a_lines_commit_stops_the_save_it_offers_to_cancel() {
    let (mut h, gate) = editor();
    edit_lines(&mut h);
    type_in_row(&mut h, 1, "X");
    type_in_row(&mut h, 2, "Y");
    gate.hold("a.txt", 0);
    commit_until_held(&mut h, &gate);
    interrupt(&mut h);
    release(&mut h, &gate);
    for (name, text) in [("a.txt", "Xone\ntwo\n"), ("b.txt", "Yone\ntwo\n")] {
        assert_eq!(disk(&h, name), "one\ntwo\n", "{name}");
        let b = visiting(&h, name).expect("open");
        assert_eq!(state(&h, b), (text.into(), true, false), "{name}");
    }
    let messages = h.buffer("Messages");
    assert!(messages.contains("Applied 2 edits, 2 not saved"), "{messages}");
}

fn save_as_c(h: &mut Harness, a: BufferId) {
    let other = h.path("c.txt");
    h.run("test.save_as", |core| async move {
        let cancel = CancelToken::detached();
        let asker = core
            .read(|r| Asker::focused(r.editor(), cancel.clone()))
            .expect("free")
            .expect("a frame");
        let to = write_path(&core, a, asker, other).expect("named");
        save_as(&core, a, to, &cancel).await.map(drop)
    });
    h.wait_for(|h| visiting(h, "c.txt") == Some(a), LIMIT)
        .expect("saved as c.txt");
}

#[test]
fn a_grep_commit_does_not_follow_a_buffer_saved_under_another_name() {
    let (mut h, gate) = editor();
    let a = open(&mut h, "a.txt");
    edit_grep(&mut h);
    type_in_row(&mut h, 1, "X");
    type_in_row(&mut h, 2, "Y");
    gate.hold("b.txt", 0);
    commit_until_held(&mut h, &gate);
    save_as_c(&mut h, a);
    release(&mut h, &gate);
    assert_eq!(disk(&h, "c.txt"), "one\ntwo\n", "no row names c.txt");
    assert_eq!(disk(&h, "a.txt"), "one\ntwo\n");
    assert_eq!(disk(&h, "b.txt"), "Yone\ntwo\n");
    assert_eq!(state(&h, a), ("one\ntwo\n".into(), false, false));
    let messages = h.buffer("Messages");
    assert!(messages.contains("Applied 1 edits, 1 refused"), "{messages}");
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread replaces a fixture symlink"
)]
fn grep_refuses_a_link_that_now_visits_another_file_with_the_same_text() {
    let (mut h, gate) = editor();
    let link = h.path("link.txt");
    if !ned_platform::test_tools::symlink_or_skip("a.txt", &link) {
        return;
    }
    let a = open(&mut h, "link.txt");
    assert_eq!(visiting(&h, "a.txt"), Some(a));
    edit_grep(&mut h);
    type_in_row(&mut h, 1, "X");
    type_in_row(&mut h, 2, "Y");
    gate.hold("b.txt", 0);
    commit_until_held(&mut h, &gate);
    h.fixture().write("c.txt", "one\ntwo\n").expect("a second copy");
    std::fs::remove_file(&link).expect("unlink");
    ned_platform::test_tools::symlink("c.txt", &link).expect("link to the copy");
    h.run("check", move |core| async move { sync::check(&core, a).await })
        .expect("checked")
        .expect("read");
    assert_eq!(visiting(&h, "c.txt"), Some(a));
    release(&mut h, &gate);
    assert_eq!(disk(&h, "a.txt"), "one\ntwo\n");
    assert_eq!(disk(&h, "c.txt"), "one\ntwo\n");
    assert_eq!(state(&h, a), ("one\ntwo\n".into(), false, false));
    assert_eq!(disk(&h, "b.txt"), "Yone\ntwo\n");
    assert!(h.buffer("Messages").contains("Applied 1 edits, 1 refused"));
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread moves a fixture file and replaces its link"
)]
fn grep_rechecks_the_name_that_merged_into_an_open_buffer() {
    let (mut h, gate) = editor();
    let link = h.path("a.txt");
    std::fs::rename(&link, h.path("source.txt")).expect("move the first file");
    if !ned_platform::test_tools::symlink_or_skip("source.txt", &link) {
        return;
    }
    let source = open(&mut h, "source.txt");
    edit_grep(&mut h);
    type_in_row(&mut h, 1, "X");
    type_in_row(&mut h, 2, "Y");
    gate.hold("b.txt", 0);
    commit_until_held(&mut h, &gate);
    std::fs::remove_file(&link).expect("unlink");
    ned_platform::test_tools::symlink("b.txt", &link).expect("change the requested name");
    release(&mut h, &gate);
    assert_eq!(disk(&h, "source.txt"), "one\ntwo\n");
    assert_eq!(state(&h, source), ("one\ntwo\n".into(), false, false));
    assert_eq!(disk(&h, "b.txt"), "Yone\ntwo\n");
    assert!(h.buffer("Messages").contains("Applied 1 edits, 1 refused"));
}

#[test]
fn grep_does_not_save_an_edit_made_while_another_file_waits() {
    let (mut h, gate) = editor();
    let b = open(&mut h, "b.txt");
    open(&mut h, "a.txt");
    edit_grep(&mut h);
    type_in_row(&mut h, 1, "X");
    type_in_row(&mut h, 2, "Y");
    gate.hold("a.txt", 1);
    commit_until_held(&mut h, &gate);
    h.update(|cx| cx.edit(b).expect("editable").insert(0, "mine ").expect("insert"));
    release(&mut h, &gate);
    assert_eq!(disk(&h, "a.txt"), "Xone\ntwo\n");
    assert_eq!(disk(&h, "b.txt"), "one\ntwo\n");
    assert_eq!(state(&h, b), ("mine Yone\ntwo\n".into(), true, false));
    assert!(h.buffer("Messages").contains("Applied 2 edits, 1 not saved"));
}

#[test]
fn a_lines_commit_only_takes_the_edits_of_its_save_hooks() {
    let (mut h, _) = editor();
    edit_lines(&mut h);
    type_in_row(&mut h, 1, "X");
    let a = visiting(&h, "a.txt").expect("open");
    lua(
        &mut h,
        r#"
        ned.on("buffer.pre_save", function(ev)
          ev.buffer:insert(0, "hook ")
          ned.sleep(1000)
        end)
    "#,
    );
    h.keys("C-c C-c");
    h.wait_for(|h| h.buffer("a.txt").starts_with("hook "), LIMIT)
        .expect("the save hook is waiting");
    h.update(|cx| cx.edit(a).expect("editable").insert(0, "mine ").expect("insert"));
    h.advance(Duration::from_secs(1)).settle();
    assert_eq!(disk(&h, "a.txt"), "one\ntwo\n");
    assert_eq!(state(&h, a), ("mine hook Xone\ntwo\n".into(), true, false));
    assert!(h.buffer("Messages").contains("Applied 1 edits, 1 not saved"));
}

#[test]
fn a_lines_commit_keeps_the_file_of_the_first_live_edit() {
    let (mut h, _) = editor();
    edit_lines(&mut h);
    type_in_row(&mut h, 1, "X");
    let a = visiting(&h, "a.txt").expect("open");
    save_as_c(&mut h, a);
    h.update(|cx| cx.edit(a).expect("editable").insert(5, "mine ").expect("insert"));
    h.keys("C-c C-c").settle();
    assert_eq!(disk(&h, "c.txt"), "Xone\ntwo\n");
    assert_eq!(disk(&h, "a.txt"), "one\ntwo\n");
    assert_eq!(state(&h, a), ("Xone\nmine two\n".into(), true, false));
    assert!(h.buffer("Messages").contains("Applied 1 edits, 1 not saved"));
}
