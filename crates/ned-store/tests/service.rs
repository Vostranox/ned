// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ned_base::{Clock, CpuPool, ManualClock, PoolConfig};
use ned_store::schema::bookmarks::{Bookmark, Bookmarks};
use ned_store::schema::menus::Menus;
use ned_store::schema::projects::Projects;
use ned_store::schema::recent::{RecentFiles, RecentRecord};
use ned_store::{HistoryValue, StoreConfig, StoreService};
use tokio::runtime::Runtime;

struct Bench {
    dir: PathBuf,
    clock: ManualClock,
    cpu: CpuPool,
    rt: Runtime,
}

impl Bench {
    fn new(name: &str) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("service-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Self {
            dir,
            clock: ManualClock::new(),
            cpu: CpuPool::new(PoolConfig::small()),
            rt,
        }
    }

    fn service(&self) -> StoreService {
        StoreService::open(StoreConfig {
            dir: self.dir.clone(),
            cpu: self.cpu.clone(),
            clock: Arc::new(self.clock.clone()),
            rt: self.rt.handle().clone(),
        })
    }

    fn load(&self, store: &StoreService) -> ned_store::LoadedStores {
        self.rt.block_on(store.load_all())
    }

    /// Wait for the writer to arm its next deadline before advancing the manual clock.
    fn settle(&self, store: &StoreService) {
        let start = self.clock.now();
        loop {
            idle(store);
            match self.clock.next_deadline() {
                Some(next) if next.duration_since(start) <= Duration::from_secs(60) => {
                    self.clock.advance_to(next);
                }
                _ => return,
            }
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn idle(store: &StoreService) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !store.is_idle() {
        assert!(Instant::now() < deadline, "the store never got idle");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn values(store: &StoreService, h: &str) -> Vec<String> {
    store.history(h).iter().map(|e| e.value.to_string()).collect()
}

#[test]
fn a_missing_file_check_keeps_a_visit_another_editor_made_in_the_same_second() {
    let bench = Bench::new("checked-forget-same-second");
    let (a, b) = (bench.service(), bench.service());
    let (theirs, recent) = (a.journal::<RecentFiles>(), b.journal::<RecentFiles>());
    bench.load(&a);
    bench.load(&b);
    let (path, other) = (Path::new("/project/notes.md"), Path::new("/project/other.md"));
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
    theirs.append(RecentRecord::visit(path, at));
    bench.settle(&a);
    recent.read(|_| ());
    bench.settle(&b);
    let visit = recent
        .read(|files| files.visit_number(path))
        .expect("B sees A's visit");
    // The intervening visit prevents same-second deduplication.
    theirs.append(RecentRecord::visit(other, at));
    theirs.append(RecentRecord::visit(path, at));
    bench.settle(&a);
    assert!(
        recent.forget_if_current(path, visit),
        "B has not read A's visits yet"
    );
    bench.settle(&b);
    let order = |files: &RecentFiles| files.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
    let expected = [path.to_path_buf(), other.to_path_buf()];
    assert_eq!(recent.read(order), expected);
    let fresh = bench.service();
    let again = fresh.journal::<RecentFiles>();
    bench.load(&fresh);
    assert_eq!(again.read(order), expected, "A's visit stays in the file");
}

#[test]
fn a_confirmed_replacement_survives_a_failed_write_and_retry() {
    let bench = Bench::new("confirmed");
    let store = bench.service();
    let menus = store.document::<Menus>("menus");
    let mut first = Menus::default();
    first.remember("git.commit", vec!["--verbose".into()]);
    bench.rt.block_on(menus.replace_saved(first.clone(), 0)).unwrap();
    let original = fs::read(bench.file("menus.json")).unwrap();
    let lock = bench.file("menus.json.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    assert!(
        bench
            .rt
            .block_on(menus.replace_saved(Menus::default(), 0))
            .is_err()
    );
    assert_eq!(*menus.get(), first);
    assert_eq!(fs::read(bench.file("menus.json")).unwrap(), original);
    fs::remove_dir(&lock).unwrap();
    bench
        .rt
        .block_on(menus.replace_saved(Menus::default(), 0))
        .unwrap();
    assert_ne!(fs::read(bench.file("menus.json")).unwrap(), original);
}

#[test]
fn documents_are_saved_after_their_delay_and_flushed_at_exit() {
    let bench = Bench::new("documents");
    let store = bench.service();
    bench.load(&store);
    let menus = store.document::<Menus>("menus");
    menus.update(|m| m.remember("git.commit", vec!["--verbose".to_owned()]));
    idle(&store);
    assert!(!bench.file("menus.json").exists(), "saved only after its delay");
    bench.clock.advance(Duration::from_millis(1_999));
    idle(&store);
    assert!(!bench.file("menus.json").exists());
    bench.clock.advance(Duration::from_millis(1));
    idle(&store);
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(bench.file("menus.json")).unwrap()).unwrap();
    assert_eq!(saved["rev"], 1);
    assert_eq!(saved["menus"]["git.commit"]["history"][0][0], "--verbose");

    store
        .document::<Projects>("projects")
        .update(|p| p.visit(Path::new("/p"), "p", std::time::SystemTime::now()));
    bench.rt.block_on(store.flush(Duration::from_secs(2)));
    assert!(bench.file("projects.json").is_file());

    let again = bench.service();
    let loaded = bench.load(&again);
    assert_eq!(loaded.documents, 0, "documents load when first used");
    let menus = again.document::<Menus>("menus");
    bench.settle(&again);
    assert_eq!(
        menus.get().menus["git.commit"].history,
        [vec!["--verbose".to_owned()]]
    );
}

#[test]
fn records_of_other_instances_take_their_place_in_file_order() {
    let bench = Bench::new("order");
    let a = bench.service();
    let b = bench.service();
    bench.load(&a);
    bench.load(&b);
    b.history_add("compile", HistoryValue::now("make"));
    bench.settle(&b);
    a.history_add("compile", HistoryValue::now("cargo build"));
    bench.settle(&a);
    assert_eq!(values(&a, "compile"), ["cargo build", "make"]);
    let fresh = bench.service();
    bench.load(&fresh);
    assert_eq!(
        values(&fresh, "compile"),
        ["cargo build", "make"],
        "as the file has them"
    );
}

#[test]
fn a_document_corrupted_between_saves_loses_nothing() {
    let bench = Bench::new("corrupted");
    let store = bench.service();
    bench.load(&store);
    let bookmarks = store.document::<Bookmarks>("bookmarks");
    let mark = |name: &str| Bookmark {
        name: name.to_owned(),
        kind: "file".to_owned(),
        path: PathBuf::from("/f"),
        pos: None,
        front: String::new(),
        rear: String::new(),
        created: 1,
        modified: 1,
        slot: None,
        stored: false,
    };
    bookmarks.update(|b| b.set(mark("one")));
    bench.settle(&store);
    fs::write(bench.file("bookmarks.json"), "{ truncated").unwrap();
    bookmarks.update(|b| b.set(mark("two")));
    bench.settle(&store);
    bench.rt.block_on(store.flush(Duration::from_secs(2)));

    let again = bench.service();
    let loaded = again.document::<Bookmarks>("bookmarks");
    bench.load(&again);
    let names: Vec<String> = loaded.get().bookmarks.iter().map(|b| b.name.clone()).collect();
    assert_eq!(names, ["one", "two"]);
    let aside = fs::read_dir(&bench.dir)
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("bookmarks.json.corrupt-")
        })
        .expect("the corrupt file is kept");
    assert_eq!(fs::read_to_string(aside.path()).unwrap(), "{ truncated");
}

#[test]
fn a_newer_journal_is_read_as_far_as_understood_and_never_written() {
    let bench = Bench::new("newer-journal");
    fs::create_dir_all(&bench.dir).unwrap();
    let future = "{\"format\":\"ned.history\",\"version\":5}\n\
                  {\"h\":\"file\",\"v\":\"/from/newer\",\"t\":1,\"extra\":true}\n";
    fs::write(bench.file("history.jsonl"), future).unwrap();
    let store = bench.service();
    let loaded = bench.load(&store);
    assert_eq!(loaded.read_only, ["history.jsonl"]);
    store.history_add("file", HistoryValue::now("/this/session"));
    bench.settle(&store);
    bench.rt.block_on(store.flush(Duration::from_secs(2)));
    assert_eq!(values(&store, "file"), ["/this/session", "/from/newer"]);
    assert_eq!(fs::read_to_string(bench.file("history.jsonl")).unwrap(), future);
}

#[test]
fn refreshing_a_newer_trust_file_keeps_a_session_only_revocation() {
    use ned_store::schema::acp_trust::{AcpTrust, DOCUMENT};

    let bench = Bench::new("trust-refresh");
    let file = bench.file("acp-trust.json");
    let newer = r#"{"format":"ned.acp_trust","version":9,"rev":1,"folders":{"/p":10}}"#;
    fs::create_dir_all(&bench.dir).unwrap();
    fs::write(&file, newer).unwrap();
    let store = bench.service();
    let trust = store.document::<AcpTrust>(DOCUMENT);
    let refresh = || bench.rt.block_on(trust.read_fresh()).unwrap();
    assert!(refresh().trusts("/p"));
    trust.update(|doc| assert!(doc.forget("/p", 11)));
    bench.settle(&store);
    assert!(!refresh().trusts("/p"));
    assert_eq!(fs::read_to_string(file).unwrap(), newer);
}

#[test]
fn a_newer_neds_files_are_never_written_and_corrupt_ones_move_aside() {
    let bench = Bench::new("newer");
    fs::create_dir_all(&bench.dir).unwrap();
    let future = "{\"format\": \"ned.menus\", \"version\": 9, \"rev\": 1, \"menus\": {}}\n";
    fs::write(bench.file("menus.json"), future).unwrap();
    fs::write(
        bench.file("history.jsonl"),
        "{\"format\":\"ned.history\",\"version\":5}\n",
    )
    .unwrap();
    fs::write(bench.file("projects.json"), "{ broken").unwrap();
    let store = bench.service();
    let menus = store.document::<Menus>("menus");
    let projects = store.document::<Projects>("projects");
    let loaded = bench.load(&store);
    assert_eq!(loaded.read_only, ["history.jsonl", "menus.json"]);
    assert_eq!(loaded.renamed_corrupt.len(), 1);
    assert!(
        loaded.renamed_corrupt[0]
            .to_string_lossy()
            .contains("projects.json.corrupt-")
    );

    menus.update(|m| m.remember("m", vec!["--x".to_owned()]));
    store.history_add("file", HistoryValue::now("/kept/in/memory"));
    projects.update(|p| p.visit(Path::new("/p"), "p", std::time::SystemTime::now()));
    bench.settle(&store);
    bench.rt.block_on(store.flush(Duration::from_secs(2)));
    assert_eq!(fs::read_to_string(bench.file("menus.json")).unwrap(), future);
    assert_eq!(
        values(&store, "file"),
        ["/kept/in/memory"],
        "kept for the session"
    );
    assert!(
        bench.file("projects.json").is_file(),
        "the corrupt file's place is taken"
    );
}
