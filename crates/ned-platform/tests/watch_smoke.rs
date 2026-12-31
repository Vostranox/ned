// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![cfg(feature = "sys")]
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use ned_base::{ManualClock, RealClock};
use ned_platform::watch::{ChangeKind, Depth, FsBatch, FsSink, IgnoreFiles, WatchHub, WatchSpec, WatchSub};

const LIMIT: Duration = Duration::from_secs(10);

#[test]
fn a_file_written_deep_in_a_watched_tree_is_reported_and_so_is_its_removal() {
    let root = scratch("smoke");
    fs::create_dir_all(root.join("a/b")).expect("the scratch tree is created");
    let hub = WatchHub::start(Arc::new(RealClock)).expect("the hub starts");
    let (_sub, rx) = subscribe(&hub, &root);
    let file = root.join("a/b/new.txt");
    fs::write(&file, "x").expect("the file is written");
    assert!(
        reported(&rx, &file, |kind| !matches!(kind, ChangeKind::Removed)),
        "the new file is reported"
    );
    fs::remove_file(&file).expect("the file is removed");
    assert!(
        reported(&rx, &file, |kind| matches!(kind, ChangeKind::Removed)),
        "its removal is reported"
    );
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn releasing_a_tree_allows_deletion_and_watches_its_replacement() {
    let root = scratch("release");
    let dir = root.join("child");
    fs::create_dir_all(&dir).expect("create tree");
    let hub = WatchHub::start(Arc::new(RealClock)).expect("start hub");
    let (_sub, rx) = subscribe(&hub, &dir);
    let pause = hub.pause_tree(&root).await;
    fs::remove_dir_all(&root).expect("remove watched tree");
    fs::create_dir_all(&dir).expect("replace tree");
    drop(pause);
    // A new subscription on the same hub acknowledges the earlier resume.
    let (_barrier, _) = subscribe(&hub, &dir);
    let file = dir.join("new.txt");
    fs::write(&file, "new").expect("create file");
    assert!(reported(&rx, &file, |kind| *kind != ChangeKind::Removed));
    fs::remove_dir_all(root).expect("remove tree");
}

#[test]
fn a_rename_within_the_tree_is_reported_as_one() {
    let root = scratch("rename");
    fs::create_dir_all(root.join("a/b")).expect("the scratch tree is created");
    let old = root.join("a/b/old.txt");
    fs::write(&old, "x").expect("written");
    let hub = WatchHub::start(Arc::new(RealClock)).expect("the hub starts");
    let (_sub, rx) = subscribe(&hub, &root);
    let new = root.join("a/new.txt");
    fs::rename(&old, &new).expect("renamed");
    let renamed = ChangeKind::Renamed { from: old.clone() };
    assert!(
        reported(&rx, &new, |kind| *kind == renamed),
        "the rename names both paths"
    );
    let (dir, moved) = (root.join("a/b"), root.join("c"));
    fs::rename(&dir, &moved).expect("the directory is renamed");
    let renamed = ChangeKind::Renamed { from: dir.clone() };
    assert!(
        reported(&rx, &moved, |kind| *kind == renamed),
        "a directory's rename too"
    );
    let inside = moved.join("x.txt");
    fs::write(&inside, "x").expect("written");
    assert!(
        reported(&rx, &inside, |kind| *kind != ChangeKind::Removed),
        "the moved directory is watched"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_flush_takes_in_the_changes_made_before_it() {
    let root = scratch("flush");
    fs::create_dir_all(root.join("a")).expect("the scratch tree is created");
    let clock = ManualClock::new();
    let hub = WatchHub::start(Arc::new(clock.clone())).expect("the hub starts");
    let (tx, rx) = mpsc::channel();
    let sink: FsSink = Arc::new(move |batch| {
        let _ = tx.send(batch);
    });
    let _sub = hub.subscribe(spec(&root), sink);
    let deadline = Instant::now() + LIMIT;
    let first = loop {
        idle(&hub);
        clock.advance(Duration::from_millis(250));
        idle(&hub);
        if let Ok(batch) = rx.try_recv() {
            break batch;
        }
        assert!(Instant::now() < deadline, "no first batch");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(first.rescan, "{first:?}");
    let file = root.join("a/new.txt");
    fs::write(&file, "x").expect("the file is written");
    // Flush before advancing the manual clock so the hub arms the debounce first.
    hub.flush();
    idle(&hub);
    clock.advance(Duration::from_millis(250));
    idle(&hub);
    let batch = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("the change, without waiting for the OS");
    assert!(batch.changes.iter().any(|c| c.path == file), "{batch:?}");
    let _ = fs::remove_dir_all(&root);
}

/// Idle includes batches waiting for the test to advance the debounce clock.
fn idle(hub: &WatchHub) {
    let deadline = Instant::now() + LIMIT;
    while !hub.is_idle() {
        assert!(Instant::now() < deadline, "the hub never got idle");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn scratch(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("watch-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    root
}

fn subscribe(hub: &WatchHub, root: &Path) -> (WatchSub, Receiver<FsBatch>) {
    let (tx, rx) = mpsc::channel();
    let sink: FsSink = Arc::new(move |batch| {
        let _ = tx.send(batch);
    });
    let sub = hub.subscribe(spec(root), sink);
    let first = rx.recv_timeout(LIMIT).expect("a new subscription rescans");
    assert!(first.rescan, "{first:?}");
    (sub, rx)
}

fn spec(root: &Path) -> WatchSpec {
    WatchSpec {
        root: root.to_path_buf(),
        depth: Depth::Tree {
            ignore: IgnoreFiles::Standard,
            exclude_git_dir: true,
        },
        filter: None,
        debounce: Duration::from_millis(20),
        max_latency: Duration::from_millis(200),
    }
}

fn reported(rx: &Receiver<FsBatch>, path: &Path, kind: impl Fn(&ChangeKind) -> bool) -> bool {
    let deadline = Instant::now() + LIMIT;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Ok(batch) = rx.recv_timeout(left) else {
            return false;
        };
        if batch.changes.iter().any(|c| c.path == path && kind(&c.kind)) {
            return true;
        }
    }
    false
}
