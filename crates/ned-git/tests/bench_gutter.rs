// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod support;

use std::path::Path;
use std::time::Instant;

use ned_base::CancelToken;
use ned_base::budget::bench_report;
use ned_git::RepoHandle;
use ned_git::blobs::BlobCache;
use ned_git::eol::{Clean, EolRule, LineEnds};
use ned_git::gutter::{Base, HunkKind};
use ned_text::{Text, TextMeta};
use support::{
    COMMITTED, Engine, Scratch, aged, engine, forty_thousand_lines, git_ok, no_auto_maintenance, scratch,
};
use tokio_util::bytes::Bytes;

#[test]
#[ignore = "bench: cargo xtask bench --report B52"]
fn b52_gutter_diff_40k() {
    let (base, now) = forty_thousand_lines();
    let now = Text::from(now.as_str());
    let base = Base::new(Bytes::from(base));
    let hunks = base.diff(&now);
    assert_eq!(hunks.len(), 600);
    for kind in [HunkKind::Changed, HunkKind::Added, HunkKind::Removed] {
        assert_eq!(hunks.iter().filter(|h| h.kind == kind).count(), 200, "{kind:?}");
    }
    bench_report("B52", "diff_40k", best_of_seven(|| base.diff(&now)), "ms");
}

fn best_of_seven<T>(run: impl Fn() -> T) -> f64 {
    let best = (0..7)
        .map(|_| {
            let start = Instant::now();
            std::hint::black_box(run());
            start.elapsed()
        })
        .min()
        .expect("runs");
    best.as_secs_f64() * 1e3
}

#[test]
#[ignore = "bench: cargo xtask bench --report B52"]
fn b52_gutter_diff_40k_auto() {
    let (base, now) = forty_thousand_lines();
    let expected = Base::new(Bytes::from(base.clone())).diff(&Text::from(now.as_str()));
    let now = Text::from(now.replace('\n', "\r\n").as_str());
    let base = Base::new(Bytes::from(base));
    let rule = EolRule {
        line_ends: LineEnds::Auto,
        ..EolRule::none()
    };
    let diff = || {
        let clean = Clean::of(&rule, &now, &TextMeta::default());
        assert_eq!(clean, Clean::StripCr);
        base.diff_as(&now, clean)
    };
    assert_eq!(diff(), expected, "the CRs change no hunk");
    bench_report("B52", "diff_40k_auto", best_of_seven(diff), "ms");
}

fn repository(name: &str) -> Scratch {
    let root = scratch(name);
    git_ok(&root, &["init", "-q", "-b", "main"]);
    no_auto_maintenance(&root);
    std::fs::write(root.join("a.txt"), "a\n").expect("written");
    aged(&root.join("a.txt"), COMMITTED);
    git_ok(&root, &["add", "a.txt"]);
    git_ok(&root, &["commit", "-q", "-m", "a"]);
    root
}

fn open(engine: &Engine, root: &Path) -> RepoHandle {
    engine
        .rt
        .block_on(engine.service.open(root))
        .expect("the repository opens")
}

fn read(engine: &Engine, cache: &BlobCache, rev: &str) -> Option<Bytes> {
    engine
        .rt
        .block_on(cache.get(rev, Path::new("a.txt"), CancelToken::detached()))
        .expect("the blob is read")
}

#[test]
fn a_repository_shares_one_blob_reader_while_a_reader_holds_it() {
    let engine = engine(|_| {});
    let root = repository("gutter-shared");
    let repo = open(&engine, &root);
    let gutter = BlobCache::shared(&repo);
    let comparison = BlobCache::shared(&repo);
    assert!(
        gutter.same(&comparison),
        "the readers share the repository's cache"
    );
    assert_eq!(read(&engine, &gutter, "HEAD").as_deref(), Some(&b"a\n"[..]));
    assert_eq!(read(&engine, &comparison, ":").as_deref(), Some(&b"a\n"[..]));
    assert_eq!(comparison.processes_started(), 1, "one cat-file serves both");
    drop((gutter, comparison));
    let later = BlobCache::shared(&repo);
    assert!(!later.is_running(), "the last clone took the process along");
    let other_dir = repository("gutter-shared-other");
    let other = open(&engine, &other_dir);
    assert!(
        !BlobCache::shared(&other).same(&later),
        "another repository has its own"
    );
}
