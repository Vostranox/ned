// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test makes its fixtures on its own thread, not on the core"
)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use ned_app::assemble::ServiceOverrides;
use ned_app::headless::{Harness, HarnessOpts};
use ned_base::CancelToken;
use ned_core::redisplay::modeline::activity;
use ned_dir::ops::{self, Item, Kind, Op};
use ned_platform::fs::local::entry_id;
use ned_platform::fs::{
    Bytes, Copied, CopyOpts, DirEntry, EntryId, SaveRequest, SavedFile, SeekRead, Stat, Vfs,
};
use tokio::sync::Notify;

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> TestDir {
        let path = std::env::temp_dir().join(format!("ned-dired-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("from")).expect("a directory");
        fs::create_dir_all(path.join("to")).expect("a directory");
        TestDir(path)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy_op(items: Vec<(PathBuf, PathBuf)>) -> Op {
    let items = items
        .into_iter()
        .map(|(from, to)| Item { from, to: Some(to) })
        .collect();
    Op::new(Kind::Copy, items, None, "test copy".to_owned())
}

/// Capture the entries at confirmation time so a later replacement is never approved.
fn delete_op(paths: &[&Path], label: &str) -> Op {
    let items = paths.iter().map(|path| Item {
        from: path.to_path_buf(),
        to: None,
    });
    Op {
        seen: paths
            .iter()
            .map(|path| entry_id(path).map(|id| (id, None)).map_err(|err| err.to_string()))
            .collect(),
        ..Op::new(Kind::Delete, items.collect(), None, label.to_owned())
    }
}

fn read(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

#[test]
fn cancelling_drops_the_queue_and_stops_the_operation_at_its_question() {
    let dir = TestDir::new("cancel-question");
    for (rel, text) in [("from/a", "new a"), ("from/b", "new b"), ("to/a", "old a")] {
        fs::write(dir.path(rel), text).expect("a file");
    }
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let copy = copy_op(vec![
        (dir.path("from/a"), dir.path("to/a")),
        (dir.path("from/b"), dir.path("to/b")),
    ]);
    let delete = Op {
        kind: Kind::Delete,
        items: vec![Item {
            from: dir.path("from/b"),
            to: None,
        }],
        label: "test delete".to_owned(),
        ..copy.clone()
    };
    h.update(|cx| {
        ops::enqueue(cx, copy);
        ops::enqueue(cx, delete);
    });
    assert!(
        h.screen().contains("Overwrite 'a'? (y, n, !, q)"),
        "the copy waits for its question:\n{}",
        h.screen()
    );
    assert_eq!(
        h.update(ops::cancel_all),
        2,
        "the running copy and the queued delete"
    );
    assert!(!h.update(|cx| ops::busy(cx.editor())), "nothing is left to run");
    assert_eq!(
        read(&dir.path("to/a")).as_deref(),
        Some("old a"),
        "a was not replaced"
    );
    assert_eq!(read(&dir.path("to/b")), None, "b was not copied");
    assert_eq!(
        read(&dir.path("from/b")).as_deref(),
        Some("new b"),
        "the delete never ran"
    );
}

#[test]
fn cancelling_a_running_copy_stops_it_at_its_next_file() {
    let (mut h, entered, release) = held_file_ops(160);
    let dir = TestDir::new("cancel-running");
    let items = ["a", "b", "c"].map(|name| {
        let path = dir.path(&format!("from/{name}"));
        fs::write(&path, "x").expect("a file");
        (path, dir.path(&format!("to/{name}")))
    });
    h.run("test.cancel", move |core| async move {
        core.update(|cx| ops::enqueue(cx, copy_op(items.into())))
            .expect("enqueue");
        // Let the destination lookup and the first copy finish. Stop during the second.
        for _ in 0..2 {
            entered.notified().await;
            release.notify_one();
        }
        entered.notified().await;
        assert_eq!(core.update(ops::cancel_all).expect("cancel"), 1);
        release.notify_one();
    })
    .expect("the task ends");
    assert_eq!(read(&dir.path("to/a")).as_deref(), Some("x"));
    assert!(!dir.path("to/c").exists(), "no third copy");
    let log = h.buffer("Messages");
    assert!(log.contains("stopped"), "the message says it stopped: {log}");
}

#[test]
fn cancelling_during_the_mkdir_lookup_prevents_creation() {
    let (mut h, entered, release) = held_file_ops(160);
    let dir = TestDir::new("cancel-mkdir");
    let path = dir.path("new");
    let mkdir = Op::new(
        Kind::Mkdir,
        vec![Item {
            from: path.clone(),
            to: None,
        }],
        None,
        "test mkdir".to_owned(),
    );
    h.run("test.cancel", move |core| async move {
        core.update(|cx| ops::enqueue(cx, mkdir)).expect("enqueue");
        entered.notified().await;
        assert_eq!(core.update(ops::cancel_all).expect("cancel"), 1);
        release.notify_one();
    })
    .expect("the task ends");
    wait_idle(&mut h);
    assert!(!path.exists());
    assert!(h.buffer("Messages").contains("stopped"));
}

/// Each lookup, copy or deletion signals the first `Notify` and waits on the second.
fn held_file_ops(cols: u16) -> (Harness, Arc<Notify>, Arc<Notify>) {
    struct HeldOps {
        inner: Arc<dyn Vfs>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }
    impl Vfs for HeldOps {
        fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.inner.read(p)
        }
        fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.inner.stat(p)
        }
        fn lstat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.inner.lstat(p)
        }
        fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.inner.create_dir_all(p)
        }
        fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.inner.list_dir(p)
        }
        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.inner.save(p, data, request)
        }
        fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                self.inner.lstat_many(paths).await
            })
        }
        fn lstat_many_checked(
            &self,
            paths: Vec<PathBuf>,
        ) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                self.inner.lstat_many_checked(paths).await
            })
        }
        fn copy_cancellable(
            &self,
            from: &Path,
            to: &Path,
            o: CopyOpts,
            _: CancelToken,
        ) -> BoxFuture<'_, io::Result<Copied>> {
            let (from, to) = (from.to_owned(), to.to_owned());
            Box::pin(async move {
                let result = self.inner.copy(&from, &to, o).await;
                self.entered.notify_one();
                self.release.notified().await;
                let bytes = result?;
                Ok(Copied {
                    bytes,
                    source_grew: self.inner.stat(&from).await?.len > bytes,
                })
            })
        }
        fn entry_ids(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<EntryId>>>> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                self.inner.entry_ids(paths).await
            })
        }
        fn remove_entry(&self, p: &Path, entry: &EntryId, _: CancelToken) -> BoxFuture<'_, io::Result<()>> {
            let (path, entry) = (p.to_owned(), entry.clone());
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                // A remote deletion can finish after cancellation.
                self.inner.remove_entry(&path, &entry, CancelToken::never()).await
            })
        }
    }

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let vfs = {
        let (entered, release) = (entered.clone(), release.clone());
        Arc::new(move |inner: Arc<dyn Vfs>| -> Arc<dyn Vfs> {
            Arc::new(HeldOps {
                inner,
                entered: entered.clone(),
                release: release.clone(),
            })
        })
    };
    let h = Harness::new(HarnessOpts {
        cols,
        services: ServiceOverrides {
            vfs: Some(vfs),
            ..Default::default()
        },
        ..Default::default()
    })
    .expect("harness");
    (h, entered, release)
}

/// The script's `hold NAME` creates a FIFO and waits for a line.
fn fake_program(program: &str, script: &str) -> Option<Harness> {
    use ned_platform::test_tools;

    if !test_tools::unix_only("The fake programs are shell scripts that wait on FIFOs.") {
        return None;
    }
    let mut h = Harness::new(HarnessOpts {
        cols: 160,
        services: ned_app::headless::ext::proc::services(),
        ..Default::default()
    })
    .expect("harness");
    let path = h.path(program);
    let prelude = r#"#!/bin/sh
set -e
hold() {
    mkfifo "$1"
    read -r line < "$1"
}
"#;
    fs::write(&path, format!("{prelude}{script}")).expect("fake program");
    test_tools::set_mode(&path, 0o755).expect("executable");
    h.update(|cx| {
        cx.services()
            .env
            .set_program(program, Some(path.into_os_string()))
    });
    Some(h)
}

#[test]
fn a_failed_bunch_retries_each_file_and_reports_its_own_error() {
    let Some(mut h) = fake_program(
        "chown",
        r#"shift 2 # owner --
echo "$#" >> runs
if [ "$#" -gt 1 ]; then
    hold bunch
    echo "bunch failed" >&2
    exit 1
fi
case "${1##*/}" in
    first) hold retry; echo "permission denied" >&2; exit 1 ;;
    last) hold waiting; echo "no such file" >&2; exit 1 ;;
esac
"#,
    ) else {
        return;
    };
    h.keys("M-x dir.ops_log RET").settle();
    let items = ["first", "ok", "last"].map(|name| Item {
        from: h.path(name),
        to: None,
    });
    let mut op = Op::new(Kind::Chown, items.into(), None, "Change owner".to_owned());
    op.arg = Some("owner".into());
    h.update(|cx| ops::enqueue(cx, op));
    h.wait_for(|h| h.path("bunch").exists(), Duration::from_secs(10))
        .expect("running the bunch");
    h.advance(Duration::from_secs(1));
    let bunch = h.screen();
    fs::write(h.path("bunch"), "\n").expect("fail the bunch");
    h.wait_for(|h| h.path("retry").exists(), Duration::from_secs(10))
        .expect("retrying first file");
    let restart = h.screen();
    fs::write(h.path("retry"), "\n").expect("release first file");
    h.wait_for(|h| h.path("waiting").exists(), Duration::from_secs(10))
        .expect("retrying last file");
    h.advance(Duration::from_secs(1));
    let retry = h.screen();
    fs::write(h.path("waiting"), "\n").expect("release chown");
    h.wait_for(
        |h| h.buffer(ops::LOG_BUFFER).contains("Chown: 2 of 3 failed"),
        Duration::from_secs(10),
    )
    .expect("finished chown");
    assert_eq!(read(&h.path("runs")).as_deref(), Some("3\n1\n1\n1\n"));
    assert!(bunch.contains("Chown 0/3 [first +2]"), "{bunch}");
    assert!(
        restart.contains("Chown 0/3") && !restart.contains("first"),
        "{restart}"
    );
    assert!(retry.contains("Chown 2/3 last"), "{retry}");
    let log = h.buffer(ops::LOG_BUFFER);
    assert!(log.contains("/first: permission denied"), "{log}");
    assert!(log.contains("/last: no such file"), "{log}");
    assert!(!log.contains("bunch failed"), "{log}");
}

#[test]
fn a_stop_request_waits_for_the_active_delete() {
    let (mut h, entered, release) = held_file_ops(160);
    let dir = TestDir::new("delete-ack");
    let active = dir.path("active");
    let later = dir.path("later");
    fs::write(&active, "").expect("first item");
    fs::write(&later, "").expect("second item");
    let op = delete_op(&[&active, &later], "Delete two files");
    h.run("delete acknowledgement", |core| async move {
        core.update(|cx| ops::enqueue(cx, op)).expect("enqueue");
        entered.notified().await;
        core.update(ops::cancel_all).expect("cancel");
        tokio::task::yield_now().await;
        assert!(
            core.read(|r| ops::busy(r.editor())).expect("read"),
            "the active delete has not returned"
        );
        release.notify_one();
    })
    .expect("release");
    assert!(!active.exists(), "the native deletion completed");
    assert!(later.exists(), "the second deletion never started");
    assert!(h.buffer("Messages").contains("Deleted 1 file, stopped"));
    assert!(h.update(|cx| activity(cx.editor(), "dir.ops").is_none()));
}

struct Changed {
    inner: Arc<dyn Vfs>,
    copies: Option<Arc<Notify>>,
    ignores_case: bool,
}

const LOST: &str = "lost";
const ADD_SIBLING: &str = "add-sibling";
const ADD_ABOVE: &str = "add-above";
const ADD_ACROSS: &str = "add-across";
const REFUSE_REMOVAL: &str = "refuse-removal";
const EDIT_ALIAS: &str = "edit-alias";
const EDIT_DURING_LINK: &str = "edit-during-link";

fn edit_during_link<'a>(
    create: BoxFuture<'a, io::Result<()>>,
    target: &Path,
    link: &Path,
) -> BoxFuture<'a, io::Result<()>> {
    if !target.ends_with(EDIT_DURING_LINK) {
        return create;
    }
    let destination = link.with_file_name("report");
    Box::pin(async move {
        create.await?;
        fs::write(destination, "edited during staging")
    })
}

impl Changed {
    fn stored(&self, path: &Path) -> PathBuf {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return path.to_owned();
        };
        let name = name.to_string_lossy().to_lowercase();
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .find(|entry| self.ignores_case && entry.file_name().to_string_lossy().to_lowercase() == name)
            .map_or_else(|| path.to_owned(), |entry| entry.path())
    }
}

impl Vfs for Changed {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.inner.read(p)
    }
    fn open_reader(&self, p: &Path) -> BoxFuture<'_, io::Result<Box<dyn SeekRead>>> {
        self.inner.open_reader(&self.stored(p))
    }
    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        self.inner.stat(&self.stored(p))
    }
    fn lstat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        self.inner.lstat(&self.stored(p))
    }
    fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
        self.inner
            .lstat_many(paths.iter().map(|path| self.stored(path)).collect())
    }
    fn stat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<Stat>>> {
        self.inner.stat_many(paths)
    }
    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.inner.list_dir(p)
    }
    fn save(&self, p: &Path, data: Bytes, m: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.inner.save(p, data, m)
    }
    fn copy(&self, from: &Path, to: &Path, o: CopyOpts) -> BoxFuture<'_, io::Result<u64>> {
        let (from, to) = (from.to_owned(), self.stored(to));
        Box::pin(async move {
            if let Some(copies) = &self.copies {
                copies.notified().await;
            }
            self.inner.copy(&from, &to, o).await
        })
    }
    fn hard_link(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        edit_during_link(self.inner.hard_link(target, link), target, link)
    }
    fn symlink(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        edit_during_link(self.inner.symlink(target, link), target, link)
    }
    fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        self.inner.remove_file(p)
    }
    fn entry_ids(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<EntryId>>>> {
        Box::pin(async move {
            let ids = self.inner.entry_ids(paths.clone()).await?;
            let failed = || Err(io::Error::other("the host went away"));
            let ids = paths
                .iter()
                .zip(ids)
                .map(|(path, id)| if path.ends_with(LOST) { failed() } else { id });
            Ok(ids.collect())
        })
    }
    fn remove_entry(&self, p: &Path, entry: &EntryId, cancel: CancelToken) -> BoxFuture<'_, io::Result<()>> {
        if p.ends_with(REFUSE_REMOVAL) {
            return Box::pin(async { Err(io::Error::other("removal failed")) });
        }
        let removal = self.inner.remove_entry(p, entry, cancel);
        if p.ends_with(EDIT_ALIAS) {
            let other = p.with_file_name("other");
            return Box::pin(async move {
                removal.await?;
                let mtime = fs::metadata(&other)?.modified()?;
                fs::write(&other, "new")?;
                ned_platform::test_tools::set_modified(&other, mtime)
            });
        }
        let sibling = if p.ends_with(ADD_SIBLING) {
            p.with_file_name("new")
        } else if p.ends_with(ADD_ABOVE) {
            p.parent().expect("nested child").with_file_name("new")
        } else if p.ends_with(ADD_ACROSS) {
            p.parent()
                .expect("nested child")
                .with_file_name("second")
                .join("new")
        } else {
            return removal;
        };
        Box::pin(async move {
            removal.await?;
            fs::write(sibling, "only copy")
        })
    }
}

fn changed(dir: &Path, copies: Option<Arc<Notify>>, ignores_case: bool) -> Harness {
    let mut h = Harness::new(HarnessOpts {
        cols: 160,
        services: ServiceOverrides {
            vfs: Some(Arc::new(move |inner| {
                Arc::new(Changed {
                    inner,
                    copies: copies.clone(),
                    ignores_case,
                })
            })),
            ..Default::default()
        },
        ..Default::default()
    })
    .expect("a harness");
    h.update(|cx| ned_dir::buffer::open_dir(cx, dir))
        .expect("a listing");
    h.settle();
    h
}

fn point_at(h: &mut Harness, name: &str) {
    h.keys("M-<").settle();
    for _ in 0..20 {
        if point_name(h) == name {
            return;
        }
        h.keys("n").settle();
    }
    panic!("no line of {name}:\n{}", h.screen());
}

fn point_name(h: &mut Harness) -> String {
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed
            .focused_frame()
            .and_then(|f| ed.focused_view(f))
            .expect("a window");
        let v = ed.views.get(view).expect("a view");
        let text = ed.buffers.get(v.buffer).expect("its buffer").text();
        let line = text.line_of(v.sels.primary().head);
        let row = text.slice(text.line_range(line)).to_string();
        row.split_whitespace().last().unwrap_or_default().to_owned()
    })
}

fn wait_idle(h: &mut Harness) {
    h.wait_for(
        |h| !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true),
        Duration::from_secs(20),
    )
    .expect("the operations end");
    h.settle();
}

#[test]
fn only_answers_queued_with_the_first_overwrite_wait_for_a_slow_copy() {
    for answers in ["y n", "y"] {
        let dir = TestDir::new("slow-overwrite");
        let items = ["a", "b"].map(|name| {
            let from = dir.path("from").join(name);
            let to = dir.path("to").join(name);
            fs::write(&from, "new").expect("source");
            fs::write(&to, "old").expect("destination");
            (from, to)
        });
        let release = Arc::new(Notify::new());
        let mut h = changed(&dir.path("from"), Some(release.clone()), false);
        point_at(&mut h, "a");
        h.update(|cx| ops::enqueue(cx, copy_op(items.into())));
        h.wait_for(|h| h.screen().contains("Overwrite 'a'?"), Duration::from_secs(5))
            .expect("first overwrite");
        h.keys(answers).advance(Duration::from_secs(1));
        assert_eq!(point_name(&mut h), "a");
        h.keys("n");
        assert_eq!(point_name(&mut h), "b", "navigation during the first copy");
        if answers == "y" {
            h.keys("M-x dir.ops_cancel RET");
        }
        release.notify_one();
        wait_idle(&mut h);
        assert_eq!(read(&dir.path("to/b")).as_deref(), Some("old"));
        if answers == "y n" {
            assert_eq!(read(&dir.path("to/a")).as_deref(), Some("new"));
            assert!(h.buffer("Messages").contains("1 skipped"));
        } else {
            assert!(h.buffer("Messages").contains("stopped"));
        }
    }
}

#[test]
fn exit_and_restart_ask_about_the_queue_and_shutdown_waits_for_the_worker() {
    use ned_core::registry::Feature;
    use ned_dir::feature::DirFeature;

    let dir = TestDir::new("exit-queue");
    let source = dir.path("from/a");
    fs::write(&source, "original").expect("a file");
    let release = Arc::new(Notify::new());
    let mut h = changed(&dir.path("from"), Some(release.clone()), false);
    let delete = delete_op(&[&source], "test delete");
    h.update(|cx| {
        ops::enqueue(cx, copy_op(vec![(source.clone(), dir.path("to/a"))]));
        ops::enqueue(cx, delete);
    });
    for action in ["exit", "restart"] {
        h.keys(&format!("M-x server.{action} RET")).settle();
        let question = format!("test copy, test delete are running. Stop them and {action}?");
        assert!(h.screen().contains(&question), "{}", h.screen());
        h.keys("n").settle();
        assert!(h.update(|cx| ops::busy(cx.editor())));
    }
    h.run("shutdown", move |core| async move {
        let mut stopped = core.update(|cx| DirFeature.shutdown(cx)).expect("shutdown");
        assert!(futures_util::poll!(stopped.as_mut()).is_pending());
        release.notify_one();
        stopped.await;
        assert!(!core.read(|r| ops::busy(r.editor())).expect("read"));
    })
    .expect("the worker finished");
    assert!(source.exists(), "the waiting deletion never ran");
}

#[test]
fn a_copy_of_the_original_prefix_keeps_the_appended_bytes() {
    for kind in [Kind::Delete, Kind::Trash] {
        append_during_copy(kind);
    }
}

fn append_during_copy(kind: Kind) {
    use std::io::Write as _;

    let (mut h, entered, release) = held_file_ops(160);
    let dir = TestDir::new("prefix-copy");
    let source = dir.path("from/log");
    fs::write(&source, "first").expect("a log");
    let copy = copy_op(vec![(source.clone(), dir.path("to/log"))]);
    h.run("append", move |core| async move {
        core.update(|cx| ops::enqueue(cx, copy)).expect("enqueue");
        entered.notified().await;
        release.notify_one(); // Destination lookup.
        entered.notified().await;
        let mut delete = delete_op(&[&source], &format!("{} log", kind.verb()));
        delete.kind = kind;
        core.update(|cx| ops::enqueue(cx, delete)).expect("confirm");
        ned_platform::fs::ops::open_append(&source, 0o600)
            .expect("open")
            .write_all(b" later")
            .expect("append");
        release.notify_one();
    })
    .expect("copy ends");
    wait_idle(&mut h);
    assert_eq!(read(&dir.path("to/log")).as_deref(), Some("first"));
    assert_eq!(read(&dir.path("from/log")).as_deref(), Some("first later"));
    assert!(
        h.buffer("Messages")
            .contains(&format!("Cancelled {} log", kind.verb()))
    );
}

#[test]
fn a_failed_copy_or_move_keeps_the_overlapping_deletion_batch_only() {
    for kind in [Kind::Copy, Kind::Move] {
        failed_transfer(kind, false);
        failed_transfer(kind, true);
    }
}

fn failed_transfer(kind: Kind, through_link: bool) {
    let dir = TestDir::new("failed-transfer");
    let [source, other, sibling] = ["a", "b", "ab"].map(|name| dir.path("from").join(name));
    for path in [&source, &other, &sibling] {
        fs::write(path, "original").expect("a file");
    }
    fs::write(dir.path("to/blocked"), "not a directory").expect("block the target");
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let mut transfer = copy_op(vec![(source.clone(), dir.path("to/blocked/a"))]);
    transfer.kind = kind;
    let delete = if through_link {
        if !ned_platform::test_tools::symlink_or_skip(dir.path("from"), dir.path("alias")) {
            return;
        }
        dir.path("alias/a")
    } else {
        source.clone()
    };
    let batch = delete_op(&[&delete, &other], "Delete pair");
    let separate = delete_op(&[&sibling], "Delete sibling");
    h.update(|cx| {
        for op in [transfer, batch, separate] {
            ops::enqueue(cx, op);
        }
    });
    wait_idle(&mut h);
    assert!(source.exists() && other.exists());
    assert!(!sibling.exists());
    assert!(h.buffer("Messages").contains("Cancelled Delete pair"));
}

#[test]
fn a_failed_directory_compression_keeps_its_source() {
    let Some(mut h) = fake_program("sh", "hold packing\nexit 1\n") else {
        return;
    };
    let root = h.path("");
    let source = h.path("src");
    h.fixture().write("src/a", "original").expect("a file");
    h.update(|cx| ned_dir::buffer::open_dir(cx, &root))
        .expect("listing");
    h.settle();
    point_at(&mut h, "src");
    h.keys("M-x dir.compress RET");
    h.wait_for(|h| h.path("packing").exists(), Duration::from_secs(10))
        .expect("packing");
    let delete = delete_op(&[&source], "Delete src");
    h.update(|cx| ops::enqueue(cx, delete));
    fs::write(h.path("packing"), "\n").expect("fail the archive");
    wait_idle(&mut h);
    assert_eq!(h.fixture().read("src/a").as_deref(), Some("original"));
    assert!(h.buffer("Messages").contains("Cancelled Delete src"));
}

#[test]
fn a_failed_copy_also_blocks_a_delete_still_checking_the_source() {
    for trash in [false, true] {
        delete_during_failed_copy(trash);
    }
}

fn enable_trash(h: &mut Harness) {
    h.run("enable trash", |core| async move {
        let vm = ned_lua::Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, "test.lua", "ned.opt.dir.delete_by_moving_to_trash = true")
            .expect("enabled");
    })
    .expect("configured");
}

#[test]
fn unsupported_trash_keeps_the_file_and_its_deletion_flag() {
    let dir = TestDir::new("unsupported-trash");
    let file = dir.path("from/report");
    fs::write(&file, "original").expect("a file");
    // Changed implements permanent deletion but has no trash.
    let mut h = changed(&dir.path("from"), None, false);
    enable_trash(&mut h);
    point_at(&mut h, "report");
    h.keys("d x").settle();
    assert!(h.screen().contains("Trash report?"), "{}", h.screen());
    h.keys("y").settle();
    wait_idle(&mut h);
    assert_eq!(read(&file).as_deref(), Some("original"));
    let log = h.buffer("Messages");
    assert!(
        log.contains("Trash: 1 of 1 failed (report: this file system does not support trash)"),
        "{log}"
    );
    h.keys("x").settle();
    assert!(h.screen().contains("Trash report?"), "{}", h.screen());
    h.keys("n").settle();
}

fn delete_during_failed_copy(trash: bool) {
    let (mut h, _, release) = held_file_ops(160);
    if trash {
        enable_trash(&mut h);
    }

    let dir = TestDir::new("checking-delete");
    let source = dir.path("from/a");
    fs::write(&source, "original").expect("a file");
    fs::write(dir.path("to/blocked"), "not a directory").expect("block the target");
    h.update(|cx| ned_dir::buffer::open_dir(cx, &dir.path("from")))
        .expect("listing");
    h.settle();
    let copy = copy_op(vec![(source.clone(), dir.path("to/blocked/a"))]);
    release.notify_one(); // Destination lookup. The copy itself waits.
    h.update(|cx| ops::enqueue(cx, copy));
    h.keys("D y");
    release.notify_one(); // Fail the copy while entry_ids still waits.
    h.wait_for(
        |h| h.core().read(|r| !ops::busy(r.editor())).unwrap_or(false),
        Duration::from_secs(5),
    )
    .expect("copy finished before confirmation");
    release.notify_one(); // Entry identity.
    h.settle();
    release.notify_one(); // File status time.
    h.settle();
    assert!(
        h.buffer("Messages")
            .contains("not deleted because test copy did not finish")
    );
    assert!(source.exists());

    if trash {
        // HeldOps does not implement the host's trash.
        return;
    }

    release.notify_one(); // Entry identity.
    h.keys("D y");
    release.notify_one(); // File status time.
    h.settle();
    release.notify_one(); // Removal.
    wait_idle(&mut h);
    assert!(!source.exists(), "a fresh request is independent");
}

#[test]
fn a_queued_deletion_removes_only_what_was_confirmed() {
    for (was_dir, becomes_dir) in [(false, true), (false, false), (true, true)] {
        let dir = TestDir::new("queued-delete");
        let (old, aside) = (dir.path("from/old"), dir.path("aside"));
        let make = |folder: bool, text: &str| {
            if folder {
                fs::create_dir(&old).expect("a directory");
                fs::write(old.join("inside"), text).expect("a file in it");
            } else {
                fs::write(&old, text).expect("a file");
            }
        };
        make(was_dir, "old");
        fs::write(dir.path("source"), "x").expect("a source");
        let release = Arc::new(Notify::new());
        let mut h = changed(&dir.path("from"), Some(release.clone()), false);
        let copy = copy_op(vec![(dir.path("source"), dir.path("to/copy"))]);
        h.update(|cx| ops::enqueue(cx, copy));
        point_at(&mut h, "old");
        h.keys("D").settle();
        let question = if was_dir {
            "Delete directory old and its contents?"
        } else {
            "Delete old?"
        };
        assert!(h.screen().contains(question), "{}", h.screen());
        h.keys("y").settle();
        assert!(old.exists(), "the deletion waits for the copy");
        fs::rename(&old, &aside).expect("the old entry moves away");
        make(becomes_dir, "valuable");
        release.notify_one();
        wait_idle(&mut h);
        let kept = if becomes_dir { old.join("inside") } else { old };
        assert_eq!(read(&kept).as_deref(), Some("valuable"), "{}", h.screen());
        let log = h.buffer("Messages");
        assert!(log.contains("Delete: 1 of 1 failed (old: "), "{log}");
        assert_eq!(read(&dir.path("to/copy")).as_deref(), Some("x"));
    }
}

#[test]
fn deleting_a_file_checks_for_rewrites_even_after_restoring_mtime() {
    if !ned_platform::test_tools::unix_only("Unix ctime records in-place changes") {
        return;
    }
    let dir = TestDir::new("delete-restored-mtime");
    let file = dir.path("from/report");
    fs::write(&file, "old").expect("original");
    let mtime = fs::metadata(&file).unwrap().modified().unwrap();
    let mut h = changed(&dir.path("from"), None, false);
    point_at(&mut h, "report");
    h.keys("D").settle();
    assert!(h.screen().contains("Delete report?"), "{}", h.screen());
    fs::write(&file, "new").expect("edit in place");
    ned_platform::test_tools::set_modified(&file, mtime).expect("restore mtime");
    h.keys("y").settle();
    wait_idle(&mut h);
    assert_eq!(read(&file).as_deref(), Some("new"));
    assert!(h.buffer("Messages").contains("1 of 1 failed"));
}

#[test]
fn deleting_two_names_of_one_file_distinguishes_an_edit_from_the_first_unlink() {
    if !ned_platform::test_tools::unix_only("Unix ctime records the in-place edit") {
        return;
    }
    for edit in [false, true] {
        let dir = TestDir::new("delete-hard-links");
        let [a, b] = ["from/a", "from/b"].map(|name| dir.path(name));
        fs::write(&a, "old").expect("original");
        fs::hard_link(&a, &b).expect("second name");
        let mtime = fs::metadata(&a).expect("original").modified().expect("mtime");
        let mut h = changed(&dir.path("from"), None, false);
        h.keys("t D").settle();
        assert!(h.screen().contains("Delete * [2 files]"), "{}", h.screen());
        if edit {
            fs::write(&b, "new").expect("edit in place");
            ned_platform::test_tools::set_modified(&b, mtime).expect("restore mtime");
        }
        h.keys("y").settle();
        wait_idle(&mut h);
        for path in [a, b] {
            if edit {
                assert_eq!(read(&path).as_deref(), Some("new"));
            } else {
                assert!(!path.exists(), "{}", h.buffer("Messages"));
            }
        }
    }
}

#[test]
fn deleting_one_name_does_not_approve_an_edit_through_the_second_name() {
    if !ned_platform::test_tools::unix_only("Unix ctime records the in-place edit") {
        return;
    }
    let dir = TestDir::new("delete-late-edit");
    let first = dir.path("from").join(EDIT_ALIAS);
    let other = dir.path("from/other");
    fs::write(&first, "old").expect("original");
    fs::hard_link(&first, &other).expect("second name");
    let mut h = changed(&dir.path("from"), None, false);
    h.keys("t D y").settle();
    wait_idle(&mut h);
    assert!(!first.exists(), "{}", h.buffer("Messages"));
    assert_eq!(read(&other).as_deref(), Some("new"));
}

#[test]
fn a_file_rewritten_in_place_while_confirming_deletion_stays() {
    let dir = TestDir::new("delete-rewritten");
    let file = dir.path("from/report");
    fs::write(&file, "old").expect("original");
    let mut h = changed(&dir.path("from"), None, false);
    point_at(&mut h, "report");
    h.keys("D").settle();
    assert!(h.screen().contains("Delete report?"), "{}", h.screen());
    fs::write(&file, "unsynced changes").expect("rewrite the same entry");
    h.keys("y").settle();
    wait_idle(&mut h);
    assert_eq!(read(&file).as_deref(), Some("unsynced changes"));
    assert!(h.buffer("Messages").contains("1 of 1 failed"));
    h.keys("g").settle();
    point_at(&mut h, "report");
    h.keys("D y").settle();
    wait_idle(&mut h);
    assert!(!file.exists(), "a fresh confirmation applies to the new contents");
}

#[test]
fn deleting_a_selected_child_cannot_hide_a_new_sibling_from_the_parent_check() {
    for add_file in [false, true] {
        let dir = TestDir::new("delete-nested");
        let folder = dir.path("from/folder");
        fs::create_dir(&folder).expect("folder");
        fs::write(folder.join("child"), "old").expect("write fixture");
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        ned_platform::test_tools::set_modified(&folder, old).expect("old mtime");
        let mut h = changed(&dir.path("from"), None, false);
        point_at(&mut h, "folder");
        h.keys("TAB").settle();
        h.keys("t D").settle();
        assert!(h.screen().contains("1 file, 1 directory"), "{}", h.screen());
        if add_file {
            fs::write(folder.join("new"), "only copy").expect("write fixture");
        }
        h.keys("y").settle();
        wait_idle(&mut h);
        if add_file {
            assert_eq!(read(&folder.join("new")).as_deref(), Some("only copy"));
        } else {
            assert!(!folder.exists(), "{}", h.buffer("Messages"));
        }
    }
}

#[test]
fn deleting_a_parent_covers_old_siblings_but_not_one_added_after_a_selected_child_is_removed() {
    for (child, nested) in [
        ("child", false),
        ("linked", false),
        (ADD_SIBLING, false),
        ("child", true),
        (ADD_SIBLING, true),
    ] {
        let dir = TestDir::new("delete-late-sibling");
        let folder = dir.path("from/folder");
        let parent = if nested {
            folder.join("sub")
        } else {
            folder.clone()
        };
        fs::create_dir_all(&parent).expect("folder");
        fs::write(parent.join(child), "selected").expect("child");
        if child == "linked" {
            fs::hard_link(parent.join(child), parent.join("other")).expect("unselected hard link");
        } else {
            fs::write(parent.join("other"), "unselected").expect("sibling");
        }
        let mut h = changed(&dir.path("from"), None, false);
        point_at(&mut h, "folder");
        h.keys("TAB").settle();
        if nested {
            point_at(&mut h, "sub");
            h.keys("TAB").settle();
        }
        for name in ["folder", child] {
            point_at(&mut h, name);
            h.keys("m").settle();
        }
        h.keys("D").settle();
        assert!(h.screen().contains("1 file, 1 directory"), "{}", h.screen());
        h.keys("y").settle();
        wait_idle(&mut h);
        assert!(!parent.join(child).exists(), "{}", h.buffer("Messages"));
        if child == ADD_SIBLING {
            assert_eq!(read(&parent.join("new")).as_deref(), Some("only copy"));
        } else {
            assert!(!folder.exists(), "{}", h.buffer("Messages"));
        }
    }
}

#[test]
fn deleting_across_branches_checks_the_second_directory_before_accepting_its_contents() {
    for child in ["linked", ADD_ACROSS] {
        let dir = TestDir::new("delete-across");
        let folder = dir.path("from/folder");
        let first = folder.join("first");
        let second = folder.join("second");
        fs::create_dir_all(&first).expect("first branch");
        fs::create_dir_all(&second).expect("second branch");
        fs::write(first.join(child), "selected").expect("first name");
        fs::hard_link(first.join(child), second.join("other")).expect("second name");
        // The new file must change the directory timestamp even on a coarse clock.
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        ned_platform::test_tools::set_modified(&second, old).expect("second directory time");
        let mut h = changed(&dir.path("from"), None, false);
        for name in ["folder", "first", "second"] {
            point_at(&mut h, name);
            h.keys("TAB").settle();
        }
        for name in ["folder", child, "other"] {
            point_at(&mut h, name);
            h.keys("m").settle();
        }
        h.keys("D").settle();
        assert!(h.screen().contains("2 files, 1 directory"), "{}", h.screen());
        h.keys("y").settle();
        wait_idle(&mut h);
        assert!(!first.join(child).exists(), "{}", h.buffer("Messages"));
        if child == ADD_ACROSS {
            assert_eq!(read(&second.join("new")).as_deref(), Some("only copy"));
            assert_eq!(read(&second.join("other")).as_deref(), Some("selected"));
        } else {
            assert!(!folder.exists(), "{}", h.buffer("Messages"));
        }
    }
}

#[test]
fn deleting_a_deep_file_checks_both_marked_directories_and_the_one_between_them() {
    for child in ["child", ADD_ABOVE, REFUSE_REMOVAL] {
        let dir = TestDir::new("delete-deep");
        let outer = dir.path("from/outer");
        let middle = outer.join("middle");
        let inner = middle.join("inner");
        fs::create_dir_all(&inner).expect("nested directories");
        fs::write(inner.join(child), "selected").expect("file");
        fs::write(middle.join("other"), "unselected").expect("old sibling");
        let mut h = changed(&dir.path("from"), None, false);
        for name in ["outer", "middle", "inner"] {
            point_at(&mut h, name);
            h.keys("TAB").settle();
        }
        for name in ["outer", "inner", child] {
            point_at(&mut h, name);
            h.keys("m").settle();
        }
        h.keys("D").settle();
        assert!(h.screen().contains("1 file, 2 directories"), "{}", h.screen());
        h.keys("y").settle();
        wait_idle(&mut h);
        if child == REFUSE_REMOVAL {
            assert_eq!(read(&inner.join(child)).as_deref(), Some("selected"));
        } else {
            assert!(!inner.exists(), "{}", h.buffer("Messages"));
        }
        if child == ADD_ABOVE {
            assert_eq!(read(&middle.join("new")).as_deref(), Some("only copy"));
        }
        if child == "child" {
            assert!(!outer.exists(), "{}", h.buffer("Messages"));
        } else {
            assert_eq!(read(&middle.join("other")).as_deref(), Some("unselected"));
        }
    }
}

#[test]
fn overwrite_all_only_covers_unchanged_conflicts() {
    let dir = TestDir::new("move-late");
    let items = ["a", "b", "c", "d"].map(|name| {
        let from = dir.path("from").join(name);
        fs::write(&from, "source").expect("write fixture");
        let to = dir.path("to").join(name);
        if name != "d" {
            fs::write(&to, "old").expect("write fixture");
        }
        (from, to)
    });
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let mut transfer = copy_op(items.into());
    transfer.kind = Kind::Move;
    h.update(|cx| ops::enqueue(cx, transfer));
    h.wait_for(|h| h.screen().contains("Overwrite 'a'?"), Duration::from_secs(5))
        .expect("first question");
    fs::write(dir.path("to/c"), "edited in place").expect("edit an existing target");
    fs::write(dir.path("to/d"), "late").expect("occupy a previously free name");
    h.keys("!").settle();
    assert!(h.screen().contains("Overwrite 'd'?"), "{}", h.screen());
    h.keys("n").settle();
    wait_idle(&mut h);
    assert_eq!(read(&dir.path("to/a")).as_deref(), Some("source"));
    assert_eq!(read(&dir.path("to/b")).as_deref(), Some("source"));
    assert_eq!(read(&dir.path("from/c")).as_deref(), Some("source"));
    assert_eq!(read(&dir.path("to/c")).as_deref(), Some("edited in place"));
    assert_eq!(read(&dir.path("from/d")).as_deref(), Some("source"));
    assert_eq!(read(&dir.path("to/d")).as_deref(), Some("late"));
}

#[test]
fn overwrite_all_keeps_a_same_length_edit_with_restored_mtime() {
    if !ned_platform::test_tools::unix_only("Unix ctime records the in-place edit") {
        return;
    }
    let dir = TestDir::new("overwrite-restored-mtime");
    let items = ["a", "b"].map(|name| {
        let from = dir.path("from").join(name);
        let to = dir.path("to").join(name);
        fs::write(&from, "source").expect("source");
        fs::write(&to, "old").expect("target");
        (from, to)
    });
    let edited = dir.path("to/b");
    let mtime = fs::metadata(&edited).expect("target").modified().expect("mtime");
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    h.update(|cx| ops::enqueue(cx, copy_op(items.into())));
    h.wait_for(|h| h.screen().contains("Overwrite 'a'?"), Duration::from_secs(5))
        .expect("first question");
    fs::write(&edited, "new").expect("edit in place");
    ned_platform::test_tools::set_modified(&edited, mtime).expect("restore mtime");
    h.keys("!").settle();
    wait_idle(&mut h);
    assert_eq!(read(&dir.path("to/a")).as_deref(), Some("source"));
    assert_eq!(read(&edited).as_deref(), Some("new"));
}

#[test]
fn moving_one_hard_link_does_not_approve_an_edit_to_another() {
    if !ned_platform::test_tools::unix_only("Unix ctime records the in-place edit") {
        return;
    }
    let dir = TestDir::new("move-edited-link");
    let first = dir.path("from/a");
    let second = dir.path("from/b");
    let target = dir.path("to/a");
    let other = dir.path("to/b");
    fs::write(&first, "old").expect("first");
    fs::write(&second, "second").expect("second");
    fs::write(&target, "original").expect("first conflict");
    fs::hard_link(&first, &other).expect("another name");
    let mtime = fs::metadata(&other).expect("target").modified().expect("mtime");
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let mut transfer = copy_op(vec![(first, target.clone()), (second.clone(), other.clone())]);
    transfer.kind = Kind::Move;
    h.update(|cx| ops::enqueue(cx, transfer));
    h.wait_for(|h| h.screen().contains("Overwrite 'a'?"), Duration::from_secs(5))
        .expect("first question");
    fs::write(&other, "new").expect("edit in place");
    ned_platform::test_tools::set_modified(&other, mtime).expect("restore mtime");
    h.keys("!").settle();
    wait_idle(&mut h);
    assert_eq!(read(&target).as_deref(), Some("new"));
    assert_eq!(read(&other).as_deref(), Some("new"));
    assert_eq!(read(&second).as_deref(), Some("second"));
}

#[test]
fn an_overwrite_cannot_destroy_another_selected_source() {
    let dir = TestDir::new("overwrite-selected");
    let from = dir.path("from/report");
    let to = dir.path("to/report");
    fs::write(&from, "first").expect("write fixture");
    fs::write(&to, "second").expect("write fixture");
    let mut targets = vec![to.clone()];
    if ned_platform::test_tools::symlink_or_skip(dir.path("to"), dir.path("alias")) {
        targets.push(dir.path("alias/report"));
    }
    for target in targets {
        let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
        let mut copy = copy_op(vec![(from.clone(), target.clone()), (to.clone(), target)]);
        copy.overwrite = true;
        h.update(|cx| ops::enqueue(cx, copy));
        wait_idle(&mut h);
        assert_eq!(read(&from).as_deref(), Some("first"));
        assert_eq!(read(&to).as_deref(), Some("second"));
    }
}

#[test]
fn a_hard_link_cannot_overwrite_an_edit_made_while_staging() {
    check_link_staging(Kind::Hardlink);
}

#[test]
fn a_symbolic_link_cannot_overwrite_an_edit_made_while_staging() {
    check_link_staging(Kind::Symlink);
}

fn check_link_staging(kind: Kind) {
    let dir = TestDir::new(&format!("{kind:?}-staging"));
    let to = dir.path("to/report");
    fs::write(&to, "original").expect("destination");
    if kind == Kind::Symlink && !ned_platform::test_tools::symlink_or_skip(&to, dir.path("probe")) {
        return;
    }
    let mut h = changed(&dir.0, None, false);

    for (source, expected) in [(EDIT_DURING_LINK, "edited during staging"), ("other", "incoming")] {
        let from = dir.path("from").join(source);
        fs::write(&from, "incoming").expect("source");
        let op = Op {
            kind,
            ..copy_op(vec![(from.clone(), to.clone())])
        };
        h.update(|cx| ops::enqueue(cx, op));
        h.wait_for(
            |h| h.screen().contains("Overwrite 'report'?"),
            Duration::from_secs(5),
        )
        .expect("overwrite question");
        h.keys("y").settle();
        wait_idle(&mut h);
        assert_eq!(read(&to).as_deref(), Some(expected));
        assert_eq!(read(&from).as_deref(), Some("incoming"));
        assert_eq!(fs::read_dir(dir.path("to")).expect("folder").count(), 1);
    }
}

#[test]
fn a_directory_merge_refuses_a_nested_edit_made_during_confirmation() {
    let dir = TestDir::new("merge-edited");
    let from = dir.path("from/folder");
    let to = dir.path("to/folder");
    for folder in [&from, &to] {
        fs::create_dir_all(folder.join("nested")).expect("directory");
    }
    let report = to.join("nested/report");
    fs::write(from.join("nested/report"), "incoming").expect("source");
    fs::write(from.join("extra"), "new").expect("other source");
    fs::write(&report, "old").expect("target");
    let copy = copy_op(vec![(from, to.clone())]);
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let asking = |h: &Harness| h.screen().contains("Overwrite 'folder'?");
    h.update(|cx| ops::enqueue(cx, copy.clone()));
    h.wait_for(asking, Duration::from_secs(5))
        .expect("merge question");
    fs::write(&report, "in-place edit").expect("edit without changing the directory");
    h.keys("y").settle();
    wait_idle(&mut h);
    assert_eq!(read(&report).as_deref(), Some("in-place edit"));
    assert!(!to.join("extra").exists(), "the merge never started");
    assert!(h.buffer("Messages").contains("1 of 1 failed"));

    h.update(|cx| ops::enqueue(cx, copy));
    h.wait_for(asking, Duration::from_secs(5))
        .expect("fresh merge question");
    h.keys("y").settle();
    wait_idle(&mut h);
    assert_eq!(read(&report).as_deref(), Some("incoming"));
    assert_eq!(read(&to.join("extra")).as_deref(), Some("new"));
}

#[test]
fn a_merge_checks_directory_links_without_following_them() {
    let dir = TestDir::new("merge-links");
    let from = dir.path("from");
    let to = dir.path("to");
    for folder in [&from, &to] {
        if !ned_platform::test_tools::symlink_or_skip(folder, folder.join("loop")) {
            return;
        }
    }
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    h.update(|cx| ops::enqueue(cx, copy_op(vec![(from.clone(), to.clone())])));
    h.wait_for(|h| h.screen().contains("Overwrite 'to'?"), Duration::from_secs(5))
        .expect("one merge question");
    h.keys("y").settle();
    wait_idle(&mut h);
    assert_eq!(
        fs::read_link(to.join("loop")).expect("copied link"),
        fs::read_link(from.join("loop")).expect("source link")
    );
}

#[test]
fn overwrite_all_still_asks_once_per_directory_merge() {
    let dir = TestDir::new("merge-all");
    let items = ["a", "b", "c", "d"].map(|name| {
        let from = dir.path("from").join(name);
        let to = dir.path("to").join(name);
        for (path, text) in [(&from, "incoming"), (&to, "original")] {
            if matches!(name, "b" | "c") {
                fs::create_dir(path).expect("directory");
                fs::write(path.join("child"), text).expect("child");
            } else {
                fs::write(path, text).expect("file");
            }
        }
        (from, to)
    });
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    h.update(|cx| ops::enqueue(cx, copy_op(items.into())));
    for (name, answer) in [("a", "!"), ("b", "y"), ("c", "n")] {
        let prompt = format!("Overwrite '{name}'?");
        h.wait_for(|h| h.screen().contains(&prompt), Duration::from_secs(5))
            .expect("overwrite question");
        h.keys(answer).settle();
    }
    wait_idle(&mut h);
    assert_eq!(read(&dir.path("to/a")).as_deref(), Some("incoming"));
    assert_eq!(read(&dir.path("to/b/child")).as_deref(), Some("incoming"));
    assert_eq!(read(&dir.path("to/c/child")).as_deref(), Some("original"));
    assert_eq!(read(&dir.path("to/d")).as_deref(), Some("incoming"));
}

#[test]
fn a_recursive_merge_cannot_replace_another_selected_source() {
    let dir = TestDir::new("merge-selected");
    let from = dir.path("from/folder");
    let to = dir.path("to/folder");
    for path in [&from, &to] {
        fs::create_dir(path).expect("folder");
    }
    fs::write(from.join("report"), "incoming").expect("write fixture");
    fs::write(to.join("report"), "original").expect("write fixture");
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let mut copy = copy_op(vec![
        (from, to.clone()),
        (to.join("report"), dir.path("to/report")),
    ]);
    copy.overwrite = true;
    h.update(|cx| ops::enqueue(cx, copy));
    wait_idle(&mut h);
    assert_eq!(read(&to.join("report")).as_deref(), Some("original"));
    assert_eq!(read(&dir.path("to/report")).as_deref(), Some("original"));
}

#[test]
fn a_queued_directory_delete_cannot_consume_an_earlier_move() {
    for through_link in [false, true] {
        move_before_delete(through_link);
    }
}

fn move_before_delete(through_link: bool) {
    let dir = TestDir::new("delete-after-move");
    let source = dir.path("from/report");
    fs::write(&source, "only copy").expect("source");
    fs::create_dir(dir.path("to/nested")).expect("inside the confirmed directory");
    let target = if through_link {
        if !ned_platform::test_tools::symlink_or_skip(dir.path("to/nested"), dir.path("alias")) {
            return;
        }
        dir.path("alias/report")
    } else {
        dir.path("to/nested/report")
    };
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let mut transfer = copy_op(vec![(source.clone(), target.clone())]);
    transfer.kind = Kind::Move;
    let delete = delete_op(&[&dir.path("to")], "Delete to");
    h.update(|cx| {
        ops::enqueue(cx, transfer);
        ops::enqueue(cx, delete);
    });
    wait_idle(&mut h);
    assert!(!source.exists());
    assert_eq!(read(&target).as_deref(), Some("only copy"));
    assert!(h.buffer("Messages").contains("Cancelled Delete to"));
}

#[test]
fn colliding_copies_cannot_authorize_a_queued_delete_of_both_sources() {
    let dir = TestDir::new("copy-collision");
    let sources = ["from/a/report", "from/b/report"].map(|p| dir.path(p));
    let target = dir.path("to/report");
    for (source, text) in sources.iter().zip(["first", "second"]) {
        fs::create_dir(source.parent().expect("parent")).expect("a directory");
        fs::write(source, text).expect("source");
    }
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let mut copy = copy_op(sources.iter().map(|p| (p.clone(), target.clone())).collect());
    copy.overwrite = true;
    let delete = delete_op(&[&sources[0], &sources[1]], "Delete originals");
    h.update(|cx| {
        ops::enqueue(cx, copy);
        ops::enqueue(cx, delete);
    });
    wait_idle(&mut h);
    assert_eq!(read(&sources[0]).as_deref(), Some("first"));
    assert_eq!(read(&sources[1]).as_deref(), Some("second"));
    assert_eq!(read(&target).as_deref(), Some("first"));
    assert!(h.buffer("Messages").contains("Cancelled Delete originals"));
}

#[test]
fn what_takes_the_name_during_the_question_is_not_deleted() {
    for folder in [false, true] {
        let dir = TestDir::new("question");
        let old = dir.path("from/old");
        let make = |text: &str| {
            if folder {
                fs::create_dir(&old).expect("a directory");
                fs::write(old.join("inside"), text).expect("a file in it");
            } else {
                fs::write(&old, text).expect("a file");
            }
        };
        make("old");
        let mut h = changed(&dir.path("from"), None, false);
        point_at(&mut h, "old");
        h.keys("D").settle();
        let question = if folder {
            "Delete directory old and its contents?"
        } else {
            "Delete old?"
        };
        assert!(h.screen().contains(question), "{}", h.screen());
        fs::rename(&old, dir.path("aside")).expect("the old entry moves away");
        make("valuable");
        h.keys("y").settle();
        wait_idle(&mut h);
        let kept = if folder { old.join("inside") } else { old };
        assert_eq!(read(&kept).as_deref(), Some("valuable"), "{}", h.screen());
        let log = h.buffer("Messages");
        assert!(
            log.contains("Delete: 1 of 1 failed (old: this is no longer the entry you confirmed)"),
            "{log}"
        );
    }
}

#[test]
fn deletion_counts_directories_separately_from_files_and_links() {
    let dir = TestDir::new("delete-kinds");
    fs::create_dir(dir.path("from/src")).expect("a directory");
    fs::write(dir.path("from/a"), "text").expect("a file");
    let link = ned_platform::test_tools::symlink_or_skip(dir.path("to"), dir.path("from/link"));
    let mut h = changed(&dir.path("from"), None, false);
    h.keys("t D").settle();
    let counts = if link {
        "2 files, 1 directory"
    } else {
        "1 file, 1 directory"
    };
    let prompt = h.buffer("Minibuf-1");
    assert!(prompt.contains(&format!("Delete * [{counts}] ")), "{prompt}");
    assert!(prompt.contains("a") && prompt.contains("src"), "{prompt}");
    h.keys("y").settle();
    wait_idle(&mut h);
    assert!(h.buffer("Messages").contains(&format!("Deleted {counts}")));
}

#[test]
fn an_entry_whose_lookup_failed_is_named_and_not_deleted() {
    let dir = TestDir::new("lost");
    for name in [LOST, "plain"] {
        fs::write(dir.path("from").join(name), "x").expect("a file");
    }
    let mut h = changed(&dir.path("from"), None, false);
    for name in [LOST, "plain"] {
        point_at(&mut h, name);
        h.keys("m").settle();
    }
    h.keys("D").settle();
    h.keys("y").settle();
    wait_idle(&mut h);
    assert!(dir.path("from/lost").exists() && !dir.path("from/plain").exists());
    let log = h.buffer("Messages");
    assert!(
        log.contains("Delete: 1 of 2 failed (lost: the host went away)"),
        "{log}"
    );
}

/// Check each entry just before deleting it. The second can change while the first waits.
#[test]
fn a_file_replaced_while_an_earlier_one_is_deleted_stays() {
    let (mut h, entered, release) = held_file_ops(160);
    let dir = TestDir::new("batch-delete");
    let [first, second] = ["first", "second"].map(|name| dir.path(name));
    for path in [&first, &second] {
        fs::write(path, "old").expect("a file");
    }
    let op = delete_op(&[&first, &second], "Delete two files");
    let replaced = (second.clone(), dir.path("aside"));
    h.run("test.replace", move |core| async move {
        core.update(|cx| ops::enqueue(cx, op)).expect("enqueue");
        entered.notified().await;
        fs::rename(&replaced.0, &replaced.1).expect("the second moves away");
        fs::write(&replaced.0, "valuable").expect("another file");
        release.notify_one();
        entered.notified().await;
        release.notify_one();
    })
    .expect("both deletions begin");
    wait_idle(&mut h);
    assert!(!first.exists());
    assert_eq!(read(&second).as_deref(), Some("valuable"));
    let log = h.buffer("Messages");
    assert!(
        log.contains("Delete: 1 of 2 failed (second: this is no longer the entry you confirmed)"),
        "{log}"
    );
}

#[test]
fn a_deletion_without_a_known_entry_is_refused() {
    let dir = TestDir::new("unasked");
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let op = Op {
        seen: Vec::new(),
        ..delete_op(&[&dir.path("from")], "Delete")
    };
    h.update(|cx| ops::enqueue(cx, op));
    wait_idle(&mut h);
    assert!(dir.path("from").exists(), "{}", h.buffer("Messages"));
}

#[test]
fn a_duplicate_takes_the_next_name_where_case_does_not_tell_names_apart() {
    let dir = TestDir::new("duplicate-case");
    fs::write(dir.path("from/report.txt"), "report").expect("a file");
    fs::write(dir.path("from/REPORT_copy.txt"), "earlier").expect("an earlier copy");
    let mut h = changed(&dir.path("from"), None, true);
    point_at(&mut h, "report.txt");
    h.record_screens().keys("M-x dir.duplicate RET");
    wait_idle(&mut h);
    assert!(
        h.screens().iter().all(|s| !s.contains("Overwrite")),
        "{}",
        h.screen()
    );
    assert_eq!(
        read(&dir.path("from/REPORT_copy.txt")).as_deref(),
        Some("earlier")
    );
    assert_eq!(
        read(&dir.path("from/report_copy2.txt")).as_deref(),
        Some("report")
    );
    assert!(h.buffer("Messages").contains("Duplicated 1 item(s)."));
}

#[test]
fn a_duplicate_follows_the_result_only_if_point_stayed_on_the_original() {
    for moved in [true, false] {
        let dir = TestDir::new("duplicate-point");
        fs::write(dir.path("from/a"), "original").expect("a file");
        fs::write(dir.path("from/b"), "other").expect("another file");
        let release = Arc::new(Notify::new());
        let mut h = changed(&dir.path("from"), Some(release.clone()), false);
        point_at(&mut h, "a");
        h.keys("M-x dir.duplicate RET").settle();
        if moved {
            point_at(&mut h, "b");
        }
        release.notify_one();
        wait_idle(&mut h);
        assert!(dir.path("from/a_copy").exists());
        assert_eq!(point_name(&mut h), if moved { "b" } else { "a_copy" });
    }
}

#[test]
fn a_duplicate_whose_name_is_taken_during_the_copy_takes_the_next_one() {
    let dir = TestDir::new("duplicate-race");
    fs::write(dir.path("from/report.txt"), "report").expect("a file");
    let release = Arc::new(Notify::new());
    let mut h = changed(&dir.path("from"), Some(release.clone()), false);
    point_at(&mut h, "report.txt");
    h.keys("M-x dir.duplicate RET").settle();
    fs::write(dir.path("from/report_copy.txt"), "theirs").expect("their file");
    release.notify_one();
    h.wait_for(
        |h| {
            release.notify_one();
            !h.core().read(|r| ops::busy(r.editor())).unwrap_or(true)
        },
        Duration::from_secs(20),
    )
    .expect("the copy ends");
    h.settle();
    assert!(!h.screen().contains("Overwrite"), "{}", h.screen());
    assert_eq!(read(&dir.path("from/report_copy.txt")).as_deref(), Some("theirs"));
    assert_eq!(
        read(&dir.path("from/report_copy2.txt")).as_deref(),
        Some("report")
    );
}

#[test]
fn a_relative_link_made_through_a_directory_link_leads_to_its_file() {
    let dir = TestDir::new("relative-link");
    fs::create_dir_all(dir.path("elsewhere/deep/sub")).expect("a directory");
    fs::write(dir.path("from/file"), "the file").expect("a file");
    if !ned_platform::test_tools::symlink_or_skip(dir.path("elsewhere/deep/sub"), dir.path("from/dest")) {
        return;
    }
    let link = |from: &str, to: &str| Item {
        from: dir.path(from),
        to: Some(dir.path(to)),
    };
    let items = vec![
        link("from/file", "from/dest/through"),
        link("from/file", "to/plain"),
        link("to", "to/itself"),
    ];
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let op = Op::new(Kind::RelativeSymlink, items, None, "relative links".to_owned());
    h.update(|cx| ops::enqueue(cx, op));
    wait_idle(&mut h);
    let log = h.buffer("Messages");
    for made in ["elsewhere/deep/sub/through", "to/plain"] {
        assert_eq!(
            read(&dir.path(made)).as_deref(),
            Some("the file"),
            "{made}: {log}"
        );
        let target = fs::read_link(dir.path(made)).expect("a link");
        assert!(target.is_relative(), "{}", target.display());
    }
    assert_eq!(
        fs::read_link(dir.path("to/plain")).expect("a link"),
        Path::new("..").join("from").join("file"),
        "a link outside any alias keeps its text"
    );
    assert_eq!(
        fs::read_link(dir.path("to/itself")).expect("a link"),
        Path::new(".")
    );
}

/// Use a second file system to force a copy instead of a rename.
#[test]
fn a_cancelled_move_to_another_drive_keeps_the_source() {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        eprintln!("no second file system here");
        return;
    }
    let dir = TestDir::new("cancel-move");
    let source = shm.join(format!("ned-cancel-move-{}", std::process::id()));
    let _ = fs::remove_dir_all(&source);
    fs::create_dir(&source).expect("a source on the other drive");
    const FILES: usize = 10_000;
    for i in 0..FILES {
        fs::write(source.join(i.to_string()), "x").expect("a file");
    }
    let to = dir.path("to");
    let op = Op::new(
        Kind::Move,
        vec![Item {
            from: source.clone(),
            to: Some(to.join("moved")),
        }],
        None,
        "test move".to_owned(),
    );
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let copies = to.clone();
    h.run("test.cancel", move |core| async move {
        core.update(|cx| ops::enqueue(cx, op)).expect("enqueue");
        // The copy has begun once its private folder is there.
        let started = std::time::Instant::now();
        while fs::read_dir(&copies).expect("the destination").count() == 0
            && started.elapsed() < Duration::from_secs(20)
        {
            tokio::task::yield_now().await;
        }
        core.update(ops::cancel_all).expect("cancel");
    })
    .expect("the task ends");
    wait_idle(&mut h);
    let left = fs::read_dir(&source).map(Iterator::count).unwrap_or_default();
    let _ = fs::remove_dir_all(&source);
    assert_eq!(left, FILES, "every file is still there");
    assert_eq!(fs::read_dir(&to).expect("the destination").count(), 0);
    let log = h.buffer("Messages");
    assert!(log.contains("Moved 0 files, stopped"), "{log}");
}
