// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The collapsed view comes from Magit. Fixed fixture dates keep object IDs stable.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fmt::Write;
use std::time::Duration;

use ned_git::parse::diff::DiffSet;
use ned_git::parse::log::LogEntry;
use ned_git::parse::refs::short_name;
use ned_git::{RepoSnapshot, Scopes};
use support::{engine, fixture, golden, scratch, testdata, wait_until};

fn demo() -> RepoSnapshot {
    let dir = scratch("status-expanded");
    fixture("demo", &dir);
    let engine = engine(|_| {});
    let repo = engine
        .rt
        .block_on(engine.service.open(&dir.join("demo/src/lib.rs")))
        .expect("the demo opens from one of its files");
    assert_eq!(
        ned_git::gix_reads::head_branch(&dir.join("demo/a.txt")).as_deref(),
        Some("main"),
        "the mode line's branch, read with gix"
    );
    let _shown = repo.interest(Scopes::STATUS_BUFFER);
    engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a refresh");
    // Watches can report fixture writes during the first refresh and trigger another.
    wait_until(Duration::from_secs(10), || repo.snapshot().stale.is_empty());
    let snapshot = repo.snapshot();
    assert_eq!(snapshot.error, None);
    assert!(snapshot.stale.is_empty(), "{:?}", snapshot.stale);
    RepoSnapshot::clone(&snapshot)
}

fn header(out: &mut String, label: &str, name: &str, subject: &str) {
    let _ = writeln!(out, "{:<10}{name} {subject}", format!("{label}:"));
}

fn headers(out: &mut String, snapshot: &RepoSnapshot) {
    let refs = &snapshot.refs;
    if let Some(head) = &refs.head {
        header(out, "Head", &head.name, &head.subject);
    }
    if let Some(upstream) = &refs.upstream {
        let label = if snapshot.head.rebase { "Rebase" } else { "Merge" };
        header(out, label, &upstream.name, &upstream.subject);
    }
    if let Some(push) = &refs.push {
        header(out, "Push", &push.name, &push.subject);
    }
    if let Some(tag) = &refs.tag {
        let _ = writeln!(out, "{:<10}{} ({})", "Tag:", tag.tag, tag.distance);
    }
    out.push('\n');
}

fn sections(snapshot: &RepoSnapshot) -> Vec<(String, Vec<String>)> {
    let mut sections = Vec::new();
    let untracked: Vec<String> = snapshot.status.untracked().map(ToString::to_string).collect();
    if !untracked.is_empty() {
        sections.push((format!("Untracked files ({})", untracked.len()), untracked));
    }
    for (title, diff) in [
        ("Unstaged changes", &snapshot.unstaged),
        ("Staged changes", &snapshot.staged),
    ] {
        if !diff.is_empty() {
            sections.push((format!("{title} ({})", diff.files.len()), diff_lines(diff)));
        }
    }
    if !snapshot.stashes.is_empty() {
        let lines = snapshot
            .stashes
            .iter()
            .map(|s| format!("{} {}", s.selector, s.message))
            .collect();
        sections.push((format!("Stashes ({})", snapshot.stashes.len()), lines));
    }
    let logs = &snapshot.logs;
    for (title, log) in [
        (
            format!("Unmerged into {}", logs.unmerged.target),
            &logs.unmerged.entries,
        ),
        ("Recent commits".to_owned(), &logs.recent.entries),
        (
            format!("Unpulled from {}", logs.unpulled.target),
            &logs.unpulled.entries,
        ),
    ] {
        if !log.is_empty() {
            sections.push((
                format!("{title} ({})", log.len()),
                log.iter().map(log_line).collect(),
            ));
        }
    }
    sections
}

fn diff_lines(diff: &DiffSet) -> Vec<String> {
    let mut lines = Vec::new();
    for file in &diff.files {
        lines.push(format!("{:<10} {}", file.status.label(), file.path));
        for hunk in &file.hunks {
            lines.push(
                String::from_utf8_lossy(file.hunk_header(hunk))
                    .trim_end()
                    .to_owned(),
            );
            lines.extend(
                file.hunk_lines(hunk)
                    .map(|l| String::from_utf8_lossy(l.text).into_owned()),
            );
        }
    }
    lines
}

fn log_line(entry: &LogEntry) -> String {
    let refs: Vec<&str> = entry
        .refs
        .iter()
        .map(|r| r.trim_start_matches("HEAD -> ").trim_start_matches("tag: "))
        .filter(|r| !(r.starts_with("refs/remotes/") && r.ends_with("/HEAD")))
        .map(short_name)
        .collect();
    let mut line = entry.short.clone();
    for name in refs {
        line.push(' ');
        line.push_str(name);
    }
    line.push(' ');
    line.push_str(&entry.subject);
    line
}

#[test]
fn the_expanded_status_matches_its_golden() {
    let snapshot = demo();
    let mut collapsed = String::new();
    headers(&mut collapsed, &snapshot);
    let mut expanded = collapsed.clone();
    for (heading, body) in sections(&snapshot) {
        collapsed.push_str(&heading);
        collapsed.push('\n');
        expanded.push_str(&heading);
        expanded.push('\n');
        for line in body {
            expanded.push_str(&line);
            expanded.push('\n');
        }
        expanded.push('\n');
    }
    let oracle =
        std::fs::read_to_string(testdata().join("../oracles/git/status-collapsed.txt")).expect("the oracle");
    assert_eq!(collapsed, oracle);
    golden("status/demo.txt", &expanded);
    assert_eq!(snapshot.status.branch.ahead_behind, Some((1, 1)));
    assert_eq!(snapshot.status.stashes, 1);
    assert_eq!(snapshot.head.branch.as_deref(), Some("main"));
    assert_eq!(
        snapshot.head.upstream.as_deref(),
        Some("refs/remotes/origin/main")
    );
    assert!(snapshot.sequence.is_none());
}
