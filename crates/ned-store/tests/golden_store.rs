// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

use ned_base::ErrorKind;
use ned_store::lock::LOCK_WAIT;
use ned_store::{DocSchema, Document, Journal, Record, SaveOutcome, StoreError};
use serde::{Deserialize, Serialize};

/// Worker request format is `<task> <worker id> <file>`. The path may contain spaces.
const WORKER: &str = "NED_STORE_GOLDEN_WORKER";

const WRITERS: u32 = 3;

const APPENDS: u32 = 20_000;

const SAVES: u32 = 40;

#[derive(Debug, Serialize, Deserialize)]
struct Line {
    w: u32,
    i: u32,
    pad: String,
}

impl Record for Line {
    const FORMAT: &'static str = "ned.test_lines";
    const VERSION: u32 = 1;
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Names {
    names: BTreeSet<String>,
}

impl DocSchema for Names {
    const FORMAT: &'static str = "ned.test_names";
    const VERSION: u32 = 2;

    fn merge(mut mine: Self, theirs: Self) -> Self {
        mine.names.extend(theirs.names);
        mine
    }

    fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError> {
        let name = v
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|_| from == 1);
        name.map(|name| Names {
            names: BTreeSet::from([name.to_owned()]),
        })
        .ok_or_else(|| StoreError::corrupt(Path::new(""), "not a version-1 document"))
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Note {
    n: u32,
}

impl Record for Note {
    const FORMAT: &'static str = "ned.test_notes";
    const VERSION: u32 = 2;

    fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError> {
        let old = v
            .get("old")
            .and_then(serde_json::Value::as_u64)
            .filter(|_| from == 1);
        old.and_then(|n| u32::try_from(n).ok())
            .map(|n| Note { n })
            .ok_or_else(|| StoreError::corrupt(Path::new(""), "not a version-1 note"))
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("store-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("the scratch directory is created");
    dir
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data/store")
        .join(name)
}

fn spawn_writers(task: &str, file: &Path) -> Vec<Child> {
    (0..WRITERS)
        .map(|w| {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["worker", "--exact", "--nocapture", "--test-threads=1"])
                .env(WORKER, format!("{task} {w} {}", file.display()));
            if task == "save" {
                cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
            } else {
                cmd.stdout(Stdio::null());
            }
            cmd.spawn().unwrap()
        })
        .collect()
}

fn wait_for(children: Vec<Child>) {
    for mut child in children {
        assert!(child.wait().unwrap().success(), "a writer failed");
    }
}

#[test]
fn worker() {
    let Ok(job) = std::env::var(WORKER) else {
        return;
    };
    let mut words = job.splitn(3, ' ');
    let (task, w, file) = (
        words.next().unwrap(),
        words.next().unwrap().parse::<u32>().unwrap(),
        PathBuf::from(words.next().unwrap()),
    );
    match task {
        "append" => {
            let journal = Journal::<Line>::open(file).unwrap();
            let pad = "p".repeat(3_000);
            for i in 0..APPENDS {
                let len = (i as usize * 37 + w as usize * 101) % 3_000;
                journal
                    .append(&Line {
                        w,
                        i,
                        pad: pad[..len].to_owned(),
                    })
                    .unwrap();
            }
        }
        "save" => save_names(file, w),
        other => panic!("unknown task {other}"),
    }
}

fn save_names(file: PathBuf, w: u32) {
    let lock = file.with_extension("json.lock");
    let mut doc = Document::<Names>::open(file).unwrap();
    println!(); // End the test runner's prefix before the first reply.
    for k in 0..SAVES {
        let mut names = doc.get().clone();
        names.names.insert(format!("w{w}-{k}"));
        doc.set(names.clone());
        let previous = doc.rev();
        println!("ready {k}");
        let outcome = loop {
            io::stdout().flush().unwrap();
            io::stdin().read_exact(&mut [0]).unwrap();
            let start = Instant::now();
            match doc.save() {
                Err(StoreError::Io {
                    path,
                    kind: ErrorKind::Busy,
                    ..
                }) if path == lock && start.elapsed() >= LOCK_WAIT => {
                    assert_eq!(doc.rev(), previous);
                    assert_eq!(doc.get(), &names);
                    println!("busy {k}");
                }
                result => break result.unwrap(),
            }
        };
        assert!(doc.rev() > previous);
        let expected = if doc.rev() == previous + 1 {
            SaveOutcome::Written
        } else {
            SaveOutcome::Merged
        };
        assert_eq!(outcome, expected);
        println!("saved {k}");
    }
}

#[test]
fn sixty_thousand_concurrent_appends_tear_no_line() {
    let dir = scratch("appends");
    let file = dir.join("lines.jsonl");
    // The header first, so no writer races to create the file.
    drop(Journal::<Line>::open(file.clone()).unwrap());
    wait_for(spawn_writers("append", &file));

    let text = fs::read_to_string(&file).unwrap();
    assert!(text.ends_with('\n'), "the last record is complete");
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some("{\"format\":\"ned.test_lines\",\"version\":1}")
    );
    let mut seen: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    let mut torn = 0;
    for line in lines {
        match serde_json::from_str::<Line>(line) {
            Ok(record) => {
                assert!(
                    seen.entry(record.w).or_default().insert(record.i),
                    "a record twice"
                );
            }
            Err(_) => torn += 1,
        }
    }
    assert_eq!(torn, 0, "torn lines");
    for w in 0..WRITERS {
        assert_eq!(seen[&w].len(), APPENDS as usize, "writer {w}'s records");
    }
    let mut journal = Journal::<Line>::open(file).unwrap();
    let stats = journal.replay(|_| {}).unwrap();
    assert_eq!((stats.records, stats.skipped), ((WRITERS * APPENDS) as usize, 0));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn concurrent_saves_merge_by_revision_and_lose_nothing() {
    let dir = scratch("merges");
    let file = dir.join("names.json");
    // Each round starts with three pending edits. A fast writer cannot keep
    // reacquiring the lock while its peers wait through a whole run of fsyncs.
    let mut writers = spawn_writers("save", &file);
    let mut replies: Vec<_> = writers
        .iter_mut()
        .map(|child| {
            BufReader::new(child.stdout.take().unwrap())
                .lines()
                .map(Result::unwrap)
                .skip_while(|s| !s.starts_with("ready "))
        })
        .collect();
    let mut committed = BTreeSet::new();
    for k in 0..SAVES {
        let ready = format!("ready {k}");
        for lines in &mut replies {
            assert_eq!(lines.next().as_ref(), Some(&ready));
        }
        // A peer can hold the lock through a slow fsync for longer than LOCK_WAIT.
        // Release the blocked writers again only after proving a peer committed.
        let mut pending: Vec<_> = (0..writers.len()).collect();
        while !pending.is_empty() {
            for &w in &pending {
                writers[w].stdin.as_mut().unwrap().write_all(b"\n").unwrap();
            }
            let before = pending.len();
            pending.retain(|&w| {
                let reply = replies[w].next().expect("writer stopped during save");
                if reply == format!("busy {k}") {
                    return true;
                }
                assert_eq!(reply, format!("saved {k}"));
                assert!(committed.insert(format!("w{w}-{k}")));
                false
            });
            assert!(pending.len() < before, "no writer saved in round {k}");
            let disk = Document::<Names>::open(file.clone()).unwrap();
            assert_eq!(disk.rev(), committed.len() as u64);
            assert_eq!(disk.get().names, committed);
        }
    }
    wait_for(writers);
    let doc = Document::<Names>::open(file).unwrap();
    let expected: BTreeSet<String> = (0..WRITERS)
        .flat_map(|w| (0..SAVES).map(move |k| format!("w{w}-{k}")))
        .collect();
    assert_eq!(doc.get().names, expected);
    assert_eq!(doc.rev(), u64::from(WRITERS * SAVES), "one revision per save");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn old_files_migrate_new_ones_stay_and_corrupt_ones_move_aside() {
    let dir = scratch("versions");

    let notes = dir.join("notes.jsonl");
    fs::copy(fixture("notes-v1.jsonl"), &notes).unwrap();
    let mut journal = Journal::<Note>::open(notes.clone()).unwrap();
    let mut read = Vec::new();
    let stats = journal.replay(|note| read.push(note.n)).unwrap();
    assert_eq!(
        (read, stats.skipped),
        (vec![1, 2, 3], 0),
        "the unreadable line was dropped"
    );
    assert!(
        fs::read_to_string(&notes)
            .unwrap()
            .starts_with("{\"format\":\"ned.test_notes\",\"version\":2}")
    );
    assert_eq!(
        fs::read_to_string(dir.join("notes.jsonl.v1.bak")).unwrap(),
        fs::read_to_string(fixture("notes-v1.jsonl")).unwrap()
    );

    let names = dir.join("names.json");
    fs::copy(fixture("names-v1.json"), &names).unwrap();
    let mut doc = Document::<Names>::open(names.clone()).unwrap();
    assert_eq!(doc.get().names, BTreeSet::from(["first".to_owned()]));
    assert_eq!(doc.rev(), 7);
    let mut grown = doc.get().clone();
    grown.names.insert("second".to_owned());
    doc.set(grown);
    assert_eq!(doc.save().unwrap(), SaveOutcome::Written);
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&names).unwrap()).unwrap();
    assert_eq!(saved["version"], 2);
    assert_eq!(saved["rev"], 8);
    assert_eq!(saved["names"], serde_json::json!(["first", "second"]));
    assert!(
        dir.join("names.json.v1.bak").is_file(),
        "the old file is backed up once"
    );

    let menus = dir.join("menus.json");
    fs::copy(fixture("menus-v9.json"), &menus).unwrap();
    let mut doc = Document::<ned_store::schema::menus::Menus>::open(menus.clone()).unwrap();
    assert!(doc.is_read_only());
    let mut changed = doc.get().clone();
    changed.remember("git.commit", vec!["--verbose".to_owned()]);
    doc.set(changed);
    assert_eq!(doc.save().unwrap(), SaveOutcome::ReadOnly);
    assert_eq!(
        fs::read(&menus).unwrap(),
        fs::read(fixture("menus-v9.json")).unwrap()
    );

    let bookmarks = dir.join("bookmarks.json");
    fs::copy(fixture("bookmarks-corrupt.json"), &bookmarks).unwrap();
    let doc = Document::<ned_store::schema::bookmarks::Bookmarks>::open(bookmarks.clone()).unwrap();
    assert!(doc.get().bookmarks.is_empty());
    let aside = doc.renamed_aside().unwrap();
    assert!(
        aside
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("bookmarks.json.corrupt-")
    );
    assert_eq!(
        fs::read(aside).unwrap(),
        fs::read(fixture("bookmarks-corrupt.json")).unwrap()
    );
    assert!(!bookmarks.exists());
    fs::remove_dir_all(&dir).unwrap();
}
