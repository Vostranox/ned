// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use ned_base::RealClock;
use ned_platform::fs::SaveRequest;
use ned_platform::fs::atomic;
use ned_platform::watch::{ChangeKind, Depth, FsBatch, FsChange, WatchHub, WatchSpec};

const LIMIT: Duration = Duration::from_secs(10);

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("watch-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("the scratch directory is created");
    dir
}

fn until(rx: &Receiver<FsBatch>, wanted: impl Fn(&FsBatch) -> bool) -> Vec<FsBatch> {
    let deadline = Instant::now() + LIMIT;
    let mut batches = Vec::new();
    loop {
        assert!(Instant::now() < deadline, "no matching batch before deadline");
        let left = deadline.saturating_duration_since(Instant::now());
        let batch = rx
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("no batch was wanted; got {batches:#?}"));
        let done = wanted(&batch);
        batches.push(batch);
        if done {
            return batches;
        }
    }
}

fn changes(batches: &[FsBatch]) -> impl Iterator<Item = &FsChange> {
    batches.iter().flat_map(|b| &b.changes)
}

#[test]
fn an_atomic_rename_over_a_watched_file_is_reported_and_the_watch_survives() {
    let root = scratch("rename-over");
    let file = root.join("a.txt");
    fs::write(&file, "v1").unwrap();
    let hub = WatchHub::start(Arc::new(RealClock)).expect("the hub starts");
    let name = file.clone();
    let spec = WatchSpec {
        root: root.clone(),
        depth: Depth::Dir,
        filter: Some(Arc::new(move |p: &Path| p == name)),
        debounce: Duration::from_millis(20),
        max_latency: Duration::from_millis(200),
    };
    let (tx, rx) = mpsc::channel();
    let _sub = hub.subscribe(
        spec,
        Arc::new(move |batch| {
            let _ = tx.send(batch);
        }),
    );
    let first = rx.recv_timeout(LIMIT).expect("a new subscription rescans");
    assert!(first.rescan && first.changes.is_empty(), "{first:?}");
    let deadline = Instant::now() + LIMIT;
    while !hub.is_idle() {
        assert!(Instant::now() < deadline, "the hub never got idle");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(hub.stats().watched, 1, "the directory is watched, not the file");

    for round in 0..2 {
        atomic::save_named(&file, format!("v{round}").as_bytes(), &SaveRequest::default()).unwrap();
        let batches = until(&rx, |b| b.changes.iter().any(|c| c.path == file));
        let renamed = changes(&batches)
            .find(|c| c.path == file)
            .expect("the save is reported");
        // The filter excludes the temporary path as a target, but the rename must retain its source.
        let ChangeKind::Renamed { from } = &renamed.kind else {
            panic!("an atomic save is a rename: {renamed:?}");
        };
        assert!(
            from.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".a.txt.tmp.")
        );
        assert!(changes(&batches).all(|c| c.path == file), "{batches:#?}");
    }
    fs::write(&file, "in place").unwrap();
    let batches = until(&rx, |b| {
        b.changes
            .iter()
            .any(|c| c.path == file && c.kind == ChangeKind::Modified)
    });
    assert!(!batches.iter().any(|b| b.rescan));
    fs::remove_dir_all(&root).unwrap();
}
