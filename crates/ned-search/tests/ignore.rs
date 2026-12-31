// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The ignore oracle uses the fd fork and rg 15.2.0.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use ned_base::CancelToken;
use ned_platform::watch::{ChangeKind, FsBatch, FsChange, WatchHub};
use ned_search::grep::{GrepBatch, GrepOptions, GrepQuery, grep};
use ned_search::walk::listing::{Expire, KEEP, Timer};
use ned_search::walk::{FdHit, FdQuery, IgnoreMode, KindFilter, ListingCache, WalkError, fd};
use parking_lot::Mutex;
use serde_json::Value;

const FIXTURE: &[(&str, &str)] = &[
    ("repo/.git/HEAD", "ref: refs/heads/main\n"),
    ("repo/.git/info/exclude", "excluded.txt\n"),
    ("repo/.gitignore", "target/\nnode_modules/\n*.log\n"),
    ("repo/.ignore", "by_ignore.txt\n"),
    ("repo/.fdignore", "by_fdignore.txt\n"),
    ("repo/.rgignore", "by_rgignore.txt\n"),
    ("repo/.hidden", "needle\n"),
    ("repo/README.md", "needle\n"),
    ("repo/TAGS", "needle\n"),
    ("repo/data.zip", "needle\n"),
    ("repo/app.log", "needle\n"),
    ("repo/excluded.txt", "needle\n"),
    ("repo/by_ignore.txt", "needle\n"),
    ("repo/by_fdignore.txt", "needle\n"),
    ("repo/by_rgignore.txt", "needle\n"),
    ("repo/src/main.rs", "fn main() { needle(); }\n"),
    ("repo/src/.env", "NEEDLE=needle\n"),
    ("repo/target/debug/build.txt", "needle\n"),
    ("repo/node_modules/pkg/index.js", "needle\n"),
    ("repo/docs/.gitignore", "draft.md\n"),
    ("repo/docs/draft.md", "needle\n"),
    ("repo/docs/guide.md", "needle\n"),
    ("plain/.gitignore", "*.txt\n"),
    ("plain/.ignore", "b.md\n"),
    ("plain/a.txt", "needle\n"),
    ("plain/b.md", "needle\n"),
    ("plain/c.rs", "needle\n"),
    ("plain/sub/d.txt", "needle\n"),
    ("top.txt", "needle\n"),
];

const SEARCHES: [&str; 2] = ["repo", "."];

const FD_FORK: &str = ".emacs.d/opt/fd/bin/fd";
const FD_ARGS: &[&str] = &[
    "-t",
    "file",
    "--sort-by-depth",
    "--hidden",
    "--prune",
    "--color=never",
    "--exclude",
    ".git",
    "--path-separator=/",
    "--and",
    ".",
    "--search-path",
    ".",
];
const RG_ARGS: &[&str] = &[
    "--null",
    "--line-buffered",
    "--color=never",
    "--max-columns=1000",
    "--path-separator",
    "/",
    "--smart-case",
    "--no-heading",
    "--with-filename",
    "--line-number",
    "--search-zip",
    "--hidden",
    "-g",
    "!TAGS",
    "-g",
    "!*.{git,zip,tar,gz,tgz,bz2,tbz2,xz,txz,zst,tzst,7z,rar,lz4,lzma,Z,jar,war}",
    "-P",
    "-e",
    "needle",
    ".",
];
const VARIANTS: [(&str, &str, Option<&str>); 6] = [
    ("fd", "fd", None),
    ("fd -I", "fd", Some("-I")),
    ("fd -u", "fd", Some("-u")),
    ("rg", "rg", None),
    ("rg --no-ignore", "rg", Some("--no-ignore")),
    ("rg -u", "rg", Some("-u")),
];

/// Inside a checkout, Git would apply `plain/`'s `.gitignore`.
fn make_fixture(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("ned-ignore-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (path, content) in FIXTURE {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
    }
    root
}

fn oracle_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/regex/ignore/expected.json")
}

fn oracle() -> BTreeMap<String, BTreeMap<String, BTreeSet<String>>> {
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(oracle_path()).unwrap()).unwrap();
    let sets = |v: &Value| -> BTreeMap<String, BTreeSet<String>> {
        v.as_object()
            .unwrap()
            .iter()
            .map(|(k, files)| {
                (
                    k.clone(),
                    files
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|f| f.as_str().unwrap().to_owned())
                        .collect(),
                )
            })
            .collect()
    };
    raw.as_object()
        .unwrap()
        .iter()
        .map(|(dir, v)| (dir.clone(), sets(v)))
        .collect()
}

fn ned_fd(dir: &Path, mode: IgnoreMode) -> BTreeSet<String> {
    let query = FdQuery::new(&["."], KindFilter::FILES, true).unwrap();
    let found = Mutex::new(Vec::<FdHit>::new());
    fd::search(dir, Some(&query), mode, None, &CancelToken::never(), &|hits| {
        found.lock().extend(hits)
    })
    .unwrap();
    found.into_inner().into_iter().map(|h| h.path).collect()
}

fn ned_listing(cache: &ListingCache, dir: &Path, mode: IgnoreMode) -> BTreeSet<String> {
    let query = FdQuery::new(&["."], KindFilter::FILES, true).unwrap();
    let listing = cache.get(dir, mode, None, &CancelToken::never()).unwrap();
    let hits = listing.filter(&query, &CancelToken::never()).unwrap();
    let depths: Vec<usize> = hits.iter().map(|&i| listing.depth(i as usize)).collect();
    assert!(
        depths.windows(2).all(|w| w[0] <= w[1]),
        "listings are shallow first"
    );
    hits.iter()
        .map(|&i| listing.path(i as usize).to_owned())
        .collect()
}

fn ned_grep(dir: &Path, mode: IgnoreMode) -> BTreeSet<String> {
    let options = GrepOptions {
        ignore: mode,
        ..GrepOptions::default()
    };
    let query = GrepQuery::new(&["needle"], &options).unwrap();
    let found = Mutex::new(Vec::new());
    let out = |batch: GrepBatch| found.lock().extend(batch.hits);
    grep(&[dir], &query, &options, None, &CancelToken::never(), &out).unwrap();
    found
        .into_inner()
        .iter()
        .map(|h| ned_platform::path::relative(dir, &h.path))
        .collect()
}

#[test]
fn walker_and_grep_respect_ignore_files_as_fd_and_rg() {
    let root = make_fixture("sets");
    let oracle = oracle();
    let cache = ListingCache::new(WatchHub::inert());
    for search in SEARCHES {
        let dir = root.join(search);
        let want = &oracle[search];
        for (variant, tool, flag) in VARIANTS {
            let mode = if flag.is_some() {
                IgnoreMode::None
            } else {
                IgnoreMode::Standard
            };
            let got = if tool == "fd" {
                ned_fd(&dir, mode)
            } else {
                ned_grep(&dir, mode)
            };
            assert_eq!(&got, &want[variant], "{search}: {variant}");
            if tool == "fd" {
                assert_eq!(
                    &ned_listing(&cache, &dir, mode),
                    &want[variant],
                    "{search}: {variant} (listing)"
                );
            }
        }
    }
    let repo = &oracle["repo"];
    assert!(!repo["fd"].contains("app.log") && repo["fd -I"].contains("app.log"));
    assert!(repo["fd"].contains(".hidden") && !repo["fd"].contains("by_fdignore.txt"));
    assert!(repo["rg"].contains("by_fdignore.txt") && !repo["rg"].contains("TAGS"));
    assert!(oracle["."]["fd"].contains("plain/a.txt"));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn listings_go_stale_when_an_ignore_file_changes() {
    let root = make_fixture("stale");
    let repo = root.join("repo");
    let hub = WatchHub::inert();
    let cache = ListingCache::new(hub.clone());
    let listed = |cache: &ListingCache| ned_listing(cache, &repo, IgnoreMode::Standard);
    assert!(!listed(&cache).contains("app.log"));
    assert!(cache.cached(&repo, IgnoreMode::Standard).is_some());
    let change = |path: PathBuf| {
        hub.inject(FsBatch {
            changes: vec![FsChange {
                path,
                kind: ChangeKind::Modified,
            }],
            rescan: false,
        })
    };
    std::fs::write(repo.join(".gitignore"), "target/\nnode_modules/\n").unwrap();
    change(repo.join(".gitignore"));
    assert!(cache.cached(&repo, IgnoreMode::Standard).is_none());
    assert!(listed(&cache).contains("app.log"));
    std::fs::write(repo.join(".git/info/exclude"), "README.md\n").unwrap();
    change(repo.join(".git/info/exclude"));
    assert!(!listed(&cache).contains("README.md"));
    change(root.join(".ignore"));
    assert!(cache.cached(&repo, IgnoreMode::Standard).is_none());
    if let Some(global) = ignore::gitignore::gitconfig_excludes_path() {
        let _ = listed(&cache);
        change(global);
        assert!(cache.cached(&repo, IgnoreMode::Standard).is_none());
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_cancelled_rebuild_leaves_the_listing_stale() {
    let root = make_fixture("cancelled");
    let plain = root.join("plain");
    let cache = ListingCache::new(WatchHub::inert());
    let listed = |cache: &ListingCache| ned_listing(cache, &plain, IgnoreMode::None);
    assert!(!listed(&cache).contains("new.rs"));
    std::fs::write(plain.join("new.rs"), "needle\n").unwrap();
    cache.invalidate(&plain);
    let cancelled = CancelToken::detached();
    cancelled.cancel();
    assert!(matches!(
        cache.get(&plain, IgnoreMode::None, None, &cancelled),
        Err(WalkError::Cancelled)
    ));
    assert!(
        cache.cached(&plain, IgnoreMode::None).is_none(),
        "a cancelled walk refreshes nothing"
    );
    assert!(listed(&cache).contains("new.rs"));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_root_no_lease_holds_is_hidden_or_dropped_with_its_watches() {
    let root = make_fixture("leased");
    let plain = root.join("plain");
    let hub = WatchHub::inert();
    let cache = Arc::new(ListingCache::new(hub.clone()));
    let mode = IgnoreMode::None;
    let cancelled = CancelToken::detached();
    cancelled.cancel();

    let lease = cache.lease(&plain, mode);
    assert!(cache.is_leased(&plain, mode));
    assert_eq!(hub.stats().subscriptions, 1, "the tree's watch");
    assert!(cache.get(&plain, mode, None, &cancelled).is_err());
    drop(lease);
    assert_eq!(hub.stats().subscriptions, 0, "a cancelled walk leaves no watch");
    assert!(cache.roots().is_empty(), "nor its root");

    let lease = cache.lease(&plain, mode);
    let listing = cache.get(&plain, mode, None, &CancelToken::never()).unwrap();
    drop(lease);
    assert!(!cache.is_leased(&plain, mode));
    assert_eq!(
        hub.stats().subscriptions,
        1,
        "a current listing keeps its watch, hidden"
    );
    let kept = cache.cached(&plain, mode).expect("kept for the next session");
    assert!(Arc::ptr_eq(&kept, &listing));
    hub.inject(FsBatch {
        changes: vec![FsChange {
            path: plain.join("new.rs"),
            kind: ChangeKind::Created,
        }],
        rescan: false,
    });
    assert!(
        cache.roots().is_empty(),
        "a change with no lease held drops the listing it makes stale"
    );
    assert_eq!(hub.stats().subscriptions, 0, "with its watch");

    let lease = cache.lease(&plain, mode);
    cache.get(&plain, mode, None, &CancelToken::never()).unwrap();
    cache.invalidate(&plain);
    assert_eq!(cache.roots().len(), 1, "a lease keeps a stale listing");
    drop(lease);
    assert!(cache.roots().is_empty(), "and it goes when its last lease does");
    assert_eq!(hub.stats().subscriptions, 0);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_root_no_lease_holds_goes_once_its_keep_time_is_over() {
    let root = make_fixture("kept");
    let plain = root.join("plain");
    let hub = WatchHub::inert();
    let queued: Arc<Mutex<Vec<(Duration, Expire)>>> = Arc::default();
    let timer: Timer = {
        let queued = Arc::clone(&queued);
        Arc::new(move |after, expire| queued.lock().push((after, expire)))
    };
    let cache = Arc::new(ListingCache::with_timer(hub.clone(), timer));
    let mode = IgnoreMode::None;
    let session = || {
        let lease = cache.lease(&plain, mode);
        let listing = cache.get(&plain, mode, None, &CancelToken::never()).unwrap();
        (lease, listing.len())
    };
    let next = || queued.lock().pop().expect("an expiry queued");

    let (lease, entries) = session();
    drop(lease);
    let (after, first) = next();
    assert_eq!(after, KEEP, "the default keep time");
    assert_eq!(cache.roots().len(), 1, "kept meanwhile");
    assert_eq!(hub.stats().subscriptions, 1, "with its watch");
    let (lease, _) = session();
    assert_eq!(first.run(), 0, "a session took it again before its time was over");
    drop(lease);
    let second = next().1;
    assert!(queued.lock().is_empty());
    assert_eq!(second.run(), entries, "its time is over: dropped");
    assert!(cache.roots().is_empty());
    assert_eq!(hub.stats().subscriptions, 0, "with its watch");

    cache.set_keep(Duration::ZERO);
    drop(session().0);
    assert!(queued.lock().is_empty(), "nothing to wait for");
    assert!(
        cache.roots().is_empty(),
        "no keep time: dropped with its last lease"
    );
    assert_eq!(hub.stats().subscriptions, 0);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_new_listing_covers_initial_rescans_delivered_with_a_change() {
    let root = make_fixture("change-and-rescan");
    let plain = root.join("plain");
    let hub = WatchHub::inert();
    let cache = Arc::new(ListingCache::new(hub.clone()));
    let mode = IgnoreMode::Standard;
    let lease = cache.lease(&plain, mode);
    let walk = || cache.get(&plain, mode, None, &CancelToken::never()).unwrap();
    let before = walk();
    // The tree's first batch names a change. The parent watches request only a rescan.
    let path = plain.join("new.rs");
    std::fs::write(&path, "").unwrap();
    hub.inject(FsBatch {
        changes: vec![FsChange {
            path,
            kind: ChangeKind::Created,
        }],
        rescan: true,
    });
    let after = walk();
    assert_eq!(after.files(), before.files() + 1);
    assert!(lease.verified(&after));
    assert!(Arc::ptr_eq(&after, &cache.cached(&plain, mode).unwrap()));
    std::fs::remove_dir_all(&root).unwrap();
}

fn oracle_stdout(variant: &str, cmd: &mut Command) -> Result<Vec<u8>, String> {
    let output = cmd.output().map_err(|e| format!("{variant}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{variant}: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(output.stdout)
}

#[test]
#[ignore = "oracle capture: needs the user's fd fork and rg 15.2.0"]
fn capture_oracle() {
    let root = make_fixture("oracle");
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
    let mut doc = serde_json::Map::new();
    for search in SEARCHES {
        let dir = root.join(search);
        let mut sets = serde_json::Map::new();
        for (variant, tool, flag) in VARIANTS {
            let (program, args) = if tool == "fd" {
                (home.join(FD_FORK), FD_ARGS)
            } else {
                (PathBuf::from("rg"), RG_ARGS)
            };
            let mut cmd = Command::new(program);
            cmd.current_dir(&dir).args(flag).args(args);
            let output = oracle_stdout(variant, &mut cmd).unwrap();
            let files: BTreeSet<String> = output
                .split(|&b| b == b'\n')
                .filter(|l| !l.is_empty())
                .map(|l| {
                    let path = l.split(|&b| b == 0).next().unwrap();
                    String::from_utf8_lossy(path).trim_start_matches("./").to_owned()
                })
                .collect();
            sets.insert(variant.to_owned(), files.into_iter().map(Value::String).collect());
        }
        doc.insert(search.to_owned(), Value::Object(sets));
    }
    let path = oracle_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&Value::Object(doc)).unwrap() + "\n",
    )
    .unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(path.exists());
}
