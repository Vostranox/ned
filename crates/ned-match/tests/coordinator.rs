// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, unbounded};
use ned_base::{CpuBudget, CpuPermit, Prio};
use ned_match::{
    Coordinator, InputEnd, ItemBatch, ItemKind, MatchPool, MatchReady, MatchSnapshot, PathMatch, Pattern,
    PatternConfig, PostRules, filter,
};

const WAIT: Duration = Duration::from_secs(20);

struct Session {
    coordinator: Coordinator,
    published: Receiver<MatchReady>,
}

impl Session {
    fn new(budget: CpuBudget) -> Self {
        Self::with(budget, PatternConfig::default())
    }

    fn with(budget: CpuBudget, config: PatternConfig) -> Self {
        let pool = Arc::new(MatchPool::new(budget).expect("the pool starts"));
        let (ready, published) = unbounded();
        let coordinator = Coordinator::spawn(pool, config, move |r| {
            let _ = ready.send(r);
        })
        .expect("the coordinator starts");
        Self {
            coordinator,
            published,
        }
    }

    fn push<S: AsRef<str>>(&self, bucket: u16, items: &[S]) {
        let mut batch = ItemBatch::in_bucket(u32::from(bucket));
        batch.extend(items);
        self.coordinator.sink().push(batch).expect("the coordinator runs");
    }

    /// The snapshot may be newer than the notification that satisfied `done`.
    fn wait(&self, done: impl Fn(&MatchReady) -> bool) -> Arc<MatchSnapshot> {
        loop {
            let r = self
                .published
                .recv_timeout(WAIT)
                .expect("a snapshot is published");
            if done(&r) {
                return self.coordinator.snapshot();
            }
        }
    }

    fn push_paths<S: AsRef<str>>(&self, bucket: u16, items: &[S], kind: ItemKind<'_>) {
        let mut batch = ItemBatch::in_bucket(u32::from(bucket));
        for item in items {
            batch.push_as(item.as_ref(), kind);
        }
        self.coordinator.sink().push(batch).expect("the coordinator runs");
    }

    fn query(&self, input: &str) -> Arc<MatchSnapshot> {
        let epoch = self.coordinator.set_query(input, PostRules::none());
        self.wait(|r| r.epoch == epoch && r.complete)
    }
}

fn texts(snapshot: &MatchSnapshot) -> Vec<String> {
    snapshot
        .rows(0..snapshot.len())
        .map(|row| row.text.to_owned())
        .collect()
}

struct Paths(u64);

impl Paths {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn pick<'a>(&mut self, words: &[&'a str]) -> &'a str {
        words[(self.next() % words.len() as u64) as usize]
    }

    fn path(&mut self) -> String {
        const WORDS: [&str; 12] = [
            "usr", "share", "lib", "Python", "icons", "test", "doc", "src", "Make", "café", "x_y", "a-b",
        ];
        const EXTS: [&str; 6] = [".png", ".py", ".h", "", ".rs", ".PNG"];
        let depth = 1 + self.next() % 5;
        let mut path = String::new();
        for _ in 0..depth {
            path.push('/');
            path.push_str(self.pick(&WORDS));
        }
        path.push_str(self.pick(&EXTS));
        path
    }
}

#[test]
fn the_first_and_last_annotations_change_the_filter_for_every_bucket() {
    let session = Session::new(CpuBudget::new(1));
    session.push(0, &["early"]);
    let epoch = session.coordinator.set_query("&ok", PostRules::none());
    let first = session.wait(|r| r.epoch == epoch && r.rows == 1);
    assert_eq!(texts(&first), ["early"]);
    let mut late = ItemBatch::in_bucket(1);
    late.push_annotated("late", ItemKind::Text, "ok");
    session.coordinator.sink().push(late).expect("push");
    session.coordinator.end_input(InputEnd::Keep);
    let filtered = session.wait(|r| r.complete);
    assert_eq!(texts(&filtered), ["late"]);
    assert!(session.query("&missing").is_empty());
    session
        .coordinator
        .revise(vec![(1, ["late"].into_iter().collect())]);
    assert_eq!(texts(&session.wait(|r| r.complete)), ["early", "late"]);
    assert_eq!(texts(&session.query("&ok")), ["early", "late"]);
}

#[test]
fn exact_case_can_restore_a_row_excluded_by_a_folded_annotation() {
    let session = Session::new(CpuBudget::new(1));
    let mut batch = ItemBatch::new();
    batch.push_annotated("X", ItemKind::Text, "bAd");
    batch.push_annotated("XX", ItemKind::Text, "bad");
    session.coordinator.sink().push(batch).expect("push");
    session.coordinator.end_input(InputEnd::Keep);
    assert_eq!(texts(&session.query("&bad")), ["X", "XX"]);
    assert_eq!(texts(&session.query("&bad X")), ["XX"]);
    assert!(session.query("!&bad").is_empty());
    assert_eq!(texts(&session.query("!&bad X")), ["X"]);
    assert!(session.query("&b[^a]d").is_empty());
    assert_eq!(texts(&session.query("&b[^a]d X")), ["X"]);
}

#[test]
fn the_cache_and_deltas_answer_like_matching_from_scratch() {
    let mut paths = Paths(0x9e37_79b9_7f4a_7c15);
    let items: Vec<String> = (0..20_000).map(|_| paths.path()).collect();
    let session = Session::new(CpuBudget::new(3));
    for slice in items[..12_000].chunks(1_000) {
        session.push(0, slice);
    }
    session.wait(|r| r.rows == 12_000);
    let typed = [
        "l",
        "li",
        "lib",
        "lib ",
        "lib p",
        "lib py",
        "lib py !",
        "lib py !t",
        "lib py !te",
        "lib py !tes",
        "lib py !te",
        "lib py",
        "lib Py",
        "lib P",
        "[^a]b",
        "[^a]b P",
        "~sp",
        "~shp",
        "~sph",
        ",ul",
        ",ulp",
        "^/us",
        "^/usr",
        "a.b",
        "x_y$",
        "caf",
        "café",
        "CAF",
        "pn",
        "png",
        "PNG",
        "",
    ];
    let config = PatternConfig::default();
    for (k, input) in typed.iter().enumerate() {
        if k == typed.len() / 2 {
            for slice in items[12_000..].chunks(1_000) {
                session.push(0, slice);
            }
            session.coordinator.end_input(InputEnd::Keep);
        }
        let epoch = session.coordinator.set_query(input, PostRules::none());
        let snapshot = session.wait(|r| r.epoch == epoch && (k < typed.len() / 2 || r.complete));
        let covered = snapshot.items();
        let expected = filter(
            &Pattern::compile(input, &config),
            items[..covered].iter().map(String::as_str),
        );
        let got: Vec<u32> = snapshot.rows(0..snapshot.len()).map(|row| row.id).collect();
        assert_eq!(got, expected, "{input:?} over {covered} items");
    }
}

fn by_name_then_path(input: &str, items: &[String]) -> Vec<u32> {
    let pattern = &Pattern::compile(input, &PatternConfig::default());
    let tier = |want: PathMatch| {
        (0u32..)
            .zip(items)
            .filter(move |(_, item)| pattern.match_path(item) == Some(want))
            .map(|(id, _)| id)
            .collect::<Vec<u32>>()
    };
    [tier(PathMatch::Name), tier(PathMatch::Path)].concat()
}

#[test]
fn paths_answer_like_matching_their_names_then_their_paths_from_scratch() {
    let mut paths = Paths(0x2545_f491_4f6c_dd1d);
    let items: Vec<String> = (0..12_000)
        .map(|k| {
            let path = paths.path();
            if k % 3 == 0 {
                format!("{}/", path.trim_end_matches('/'))
            } else {
                path
            }
        })
        .collect();
    let session = Session::new(CpuBudget::new(3));
    for slice in items[..8_000].chunks(1_000) {
        session.push_paths(0, slice, ItemKind::Path);
    }
    session.wait(|r| r.rows == 8_000);
    let typed = [
        "l",
        "li",
        "lib",
        "lib ",
        "lib p",
        "lib py",
        "lib py !",
        "lib py !t",
        "lib py !te",
        "lib py",
        "lib Py",
        "s",
        "sh",
        "sha",
        "share i",
        "share ic",
        "~sp",
        "~shp",
        ",ul",
        ",ulp",
        "^/us",
        "^us",
        "^usr",
        "^usr s",
        "^l",
        "^li",
        "^lib",
        "^lib p",
        "lib",
        "lib ^p",
        "lib ^py",
        "doc$",
        "/doc",
        "a.b",
        "caf",
        "CAF",
        "png",
        "PNG",
        "",
    ];
    for (k, input) in typed.iter().enumerate() {
        if k == typed.len() / 2 {
            for slice in items[8_000..].chunks(1_000) {
                session.push_paths(0, slice, ItemKind::Path);
            }
            session.coordinator.end_input(InputEnd::Keep);
        }
        let epoch = session.coordinator.set_query(input, PostRules::none());
        let snapshot = session.wait(|r| r.epoch == epoch && (k < typed.len() / 2 || r.complete));
        let covered = snapshot.items();
        let got: Vec<u32> = snapshot.rows(0..snapshot.len()).map(|row| row.id).collect();
        let expected = by_name_then_path(input, &items[..covered]);
        assert_eq!(snapshot.len(), expected.len(), "{input:?}: the count");
        let first = got.iter().zip(&expected).position(|(a, b)| a != b);
        assert!(
            got == expected,
            "{input:?} over {covered} items: {} rows for {}, first difference at {first:?}",
            got.len(),
            expected.len()
        );
    }
}

#[test]
fn a_path_its_source_matched_by_path_follows_the_names_and_a_dir_joins_a_name() {
    let session = Session::new(CpuBudget::new(1));
    session.push_paths(0, &["a/b/file"], ItemKind::PathMatched);
    session.push_paths(0, &["c/file"], ItemKind::Path);
    session.push_paths(0, &["file.rs"], ItemKind::InDir("~/src/a/"));
    session.push(0, &["file/x"]);
    session.coordinator.end_input(InputEnd::Keep);
    session.wait(|r| r.complete);
    assert_eq!(
        texts(&session.query("")),
        ["c/file", "file.rs", "file/x", "a/b/file"]
    );
    assert_eq!(
        texts(&session.query("file")),
        ["c/file", "file.rs", "file/x", "a/b/file"]
    );
    assert_eq!(texts(&session.query("file src")), ["file.rs"]);
    let epoch = session
        .coordinator
        .set_query("fi", PostRules::input_first("file.rs", false, None));
    let snapshot = session.wait(|r| r.epoch == epoch && r.complete);
    assert_eq!(
        texts(&snapshot),
        ["file.rs", "c/file", "file/x", "a/b/file"],
        "the post-rules compare the name"
    );
    let runs: Vec<(usize, Vec<String>)> = snapshot.runs().map(|(first, run)| (first, texts(&run))).collect();
    assert_eq!(
        runs,
        [
            (1, vec!["c/file".into(), "file/x".into()]),
            (3, vec!["a/b/file".into()])
        ]
    );
}

#[test]
fn path_matches_follow_the_bucket_ranking() {
    let separate = &[(0, 2), (2, 1), (3, 1)][..];
    let combined = &[(0, 1), (1, 3)][..];
    for (ranked_buckets, rows, expected_runs) in [
        (false, ["src/ab/x", "ab/y", "q/ab", "ab/z"], separate),
        (true, ["q/ab", "src/ab/x", "ab/y", "ab/z"], combined),
    ] {
        let config = PatternConfig {
            ranked_buckets,
            ..PatternConfig::default()
        };
        let session = Session::with(CpuBudget::new(1), config);
        session.push_paths(2, &["ab/z", "q/ab"], ItemKind::Path);
        session.push_paths(1, &["src/ab/x", "ab/y"], ItemKind::Path);
        session.coordinator.end_input(InputEnd::Keep);
        session.wait(|r| r.complete);
        let snapshot = session.query("ab");
        assert_eq!(texts(&snapshot), rows, "ranked_buckets = {ranked_buckets}");
        let runs: Vec<_> = snapshot.runs().map(|(first, run)| (first, run.len())).collect();
        assert_eq!(runs, expected_runs, "ranked_buckets = {ranked_buckets}");
    }
}

#[test]
fn a_query_after_the_end_is_answered_while_the_buckets_sort() {
    let budget = CpuBudget::new(2);
    let session = Session::new(budget.clone());
    session.push(1, &["b/x", "a/x"]);
    session.push(0, &["z", "y"]);
    session.wait(|r| r.rows == 4);
    // The sort waits for a shared permit while matching uses the Interactive reservation.
    let held: Vec<CpuPermit> = (0..budget.size())
        .map(|_| budget.try_acquire(Prio::Background).expect("a shared permit"))
        .collect();
    session.coordinator.end_input(InputEnd::SortBuckets);
    let epoch = session.coordinator.set_query("x", PostRules::none());
    let first = session.wait(|r| r.epoch == epoch);
    assert!(!first.is_complete(), "the buckets are not sorted yet");
    assert_eq!(texts(&first), ["b/x", "a/x"]);
    drop(held);
    let sorted = session.wait(|r| r.epoch == epoch && r.complete);
    assert_eq!(texts(&sorted), ["a/x", "b/x"]);
}

#[test]
fn a_newer_query_supersedes_a_running_one() {
    use ned_match::{Case, Dialect, ItemMatcher, Translation};

    #[derive(Clone)]
    struct Blocking {
        started: crossbeam_channel::Sender<()>,
        resume: Receiver<()>,
    }

    impl Dialect for Blocking {
        fn regexp(&self, pattern: &str, _: Case) -> Option<Translation> {
            (pattern == "old").then(|| Translation::Item(Arc::new(self.clone())))
        }
    }

    impl ItemMatcher for Blocking {
        fn is_match(&self, _: &str) -> bool {
            self.started.send(()).expect("signal");
            self.resume.recv_timeout(WAIT).expect("resume");
            true
        }

        fn spans(&self, _: &str, _: &mut Vec<std::ops::Range<usize>>) -> bool {
            true
        }
    }

    let (started, running) = unbounded();
    let (release, resume) = unbounded();
    let config = PatternConfig {
        dialect: Some(Arc::new(Blocking { started, resume })),
        ..PatternConfig::default()
    };
    let session = Session::with(CpuBudget::new(1), config);
    session.push(0, &["row"]);
    session.coordinator.end_input(InputEnd::Keep);
    session.wait(|r| r.complete);
    session.coordinator.set_query("old", PostRules::none());
    running.recv_timeout(WAIT).expect("a match is in progress");
    let last = session.coordinator.set_query("new", PostRules::none());
    release.send(()).expect("release");
    let next = session.published.recv_timeout(WAIT).expect("result");
    assert_eq!((next.epoch, next.rows), (last, 0));
}

#[test]
fn promoting_an_exact_location_keeps_the_other_destinations() {
    let session = Session::new(CpuBudget::new(1));
    session.push(0, &["initial", "init"]);
    session.push(1, &["init"]);
    session.coordinator.end_input(InputEnd::Keep);
    let rules = PostRules::input_first("init", false, None).keep_duplicates(true);
    let epoch = session.coordinator.set_query("init", rules);
    let snapshot = session.wait(|r| r.epoch == epoch && r.complete);
    let ids: Vec<_> = snapshot.rows(0..snapshot.len()).map(|row| row.id).collect();
    assert_eq!(ids, [1, 0, 2]);
}

#[test]
fn post_rules_move_their_strings_to_the_front() {
    let session = Session::new(CpuBudget::new(1));
    session.push(0, &["src/main.rs", "src", "lib.rs", "src/", "src"]);
    session.coordinator.end_input(InputEnd::Keep);
    let epoch = session
        .coordinator
        .set_query("src", PostRules::input_first("src", true, Some("lib.rs")));
    let snapshot = session.wait(|r| r.epoch == epoch && r.complete);
    assert_eq!(texts(&snapshot), ["src", "src/", "src/main.rs"]);
    let epoch = session
        .coordinator
        .set_query("s", PostRules::input_first("s", true, Some("lib.rs")));
    let snapshot = session.wait(|r| r.epoch == epoch && r.complete);
    assert_eq!(texts(&snapshot), ["lib.rs", "src/main.rs", "src", "src/", "src"]);
}
