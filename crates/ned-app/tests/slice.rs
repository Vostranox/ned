// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the test thread prepares files and waits for the editor"
)]

mod common;

use common::{harness, harness_with};
use ned_app::headless::Harness;
use ned_core::buffer::BufferFlags;

#[test]
fn saving_writes_the_file_atomically_and_clears_the_modified_flag() {
    let mut h = harness_with(&[("notes.txt", "first line\n")]);
    h.keys("C-x C-f notes.txt RET");
    assert_eq!(h.buffer("notes.txt"), "first line\n");
    h.keys("M->");
    h.type_text("second line\n");
    assert_eq!(mark_after(&h, "notes.txt"), Some(MODIFIED), "{}", h.screen());
    h.keys("C-x C-s");
    assert_eq!(
        h.fixture().read("notes.txt").as_deref(),
        Some("first line\nsecond line\n")
    );
    assert_eq!(mark_after(&h, "notes.txt"), Some(' '), "{}", h.screen());
    let leftovers: Vec<_> = std::fs::read_dir(h.fixture().dir())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(leftovers, ["notes.txt"], "no temporary file is left");
}

/// Only self-inserts with an absolute count below 2 can join an undo group.
#[test]
fn a_counted_self_insert_is_an_undo_group_of_its_own() {
    let mut h = harness();
    h.keys("x C-u 3 a b");
    assert_eq!(h.buffer("scratch"), "xaaab");
    h.keys("C-/");
    assert_eq!(h.buffer("scratch"), "xaaa");
    h.keys("C-/");
    assert_eq!(h.buffer("scratch"), "x");
    h.keys("C-/");
    assert_eq!(h.buffer("scratch"), "");
}

#[test]
fn undo_after_a_break_undoes_the_undos() {
    let mut h = harness();
    h.type_text("one");
    h.keys("RET");
    h.type_text("two");
    h.keys("C-/");
    assert_eq!(h.buffer("scratch"), "one\n");
    h.keys("C-f");
    h.keys("C-/");
    assert_eq!(h.buffer("scratch"), "one\ntwo");
}

#[test]
fn undoing_to_the_saved_text_leaves_the_buffer_unmodified() {
    let mut h = harness_with(&[("a.txt", "saved\n")]);
    h.keys("C-x C-f a.txt RET");
    h.type_text("x");
    assert_eq!(mark_after(&h, "a.txt"), Some(MODIFIED), "{}", h.screen());
    h.keys("C-/");
    assert_eq!(h.buffer("a.txt"), "saved\n");
    assert_eq!(mark_after(&h, "a.txt"), Some(' '), "{}", h.screen());
}

#[test]
fn a_visit_that_fails_leaves_the_window_and_the_next_visit_reads_again() {
    if !ned_platform::test_tools::unix_only("A FIFO: Windows has no named pipes in the file system.") {
        return;
    }
    let mut h = harness();
    // A directory would open a listing instead of failing the visit.
    let made = std::process::Command::new("mkfifo")
        .arg(h.path("pipe"))
        .status()
        .expect("mkfifo runs");
    assert!(made.success(), "a FIFO in the fixture");
    h.type_text("kept");
    h.keys("C-x C-f pipe RET");
    let screen = h.screen();
    assert!(
        screen.contains("scratch"),
        "the window shows its buffer again: {screen}"
    );
    let visiting = |h: &Harness, name: &str| {
        h.core()
            .read(|r| r.editor().buffers.by_name(name).is_some())
            .expect("the editor is free")
    };
    assert!(!visiting(&h, "pipe"), "the failed visit left no buffer");

    std::fs::remove_file(h.path("pipe")).expect("the fixture is writable");
    h.fixture()
        .write("pipe", "café\n")
        .expect("the fixture is writable");
    h.keys("C-x C-f pipe RET");
    assert_eq!(h.buffer("pipe"), "café\n", "the next visit reads the file again");
    assert_eq!(h.buffer("scratch"), "kept");
}

#[test]
fn saving_an_unmodified_new_file_creates_it() {
    let mut h = harness();
    h.keys("C-x C-f empty.txt RET C-x C-s");
    assert_eq!(h.fixture().read("empty.txt").as_deref(), Some(""));
}

#[test]
fn undo_is_refused_in_a_read_only_buffer() {
    let mut h = harness_with(&[("ro.txt", "text\n")]);
    h.keys("C-x C-f ro.txt RET");
    h.type_text("x");
    h.update(|cx| {
        let ed = cx.editor();
        if let Some(b) = ed.buffers.by_name("ro.txt").and_then(|b| ed.buffers.get_mut(b)) {
            b.flags.insert(BufferFlags::READ_ONLY);
        }
    });
    h.keys("C-/");
    assert_eq!(h.buffer("ro.txt"), "xtext\n");
}

fn mode_line_of(h: &Harness, name: &str) -> String {
    let bar = h.snapshot().frames[0].mode_line.as_ref().expect("mode line");
    let line = ned_app::headless::screen::rows_text(h.snapshot(), std::slice::from_ref(&bar.row));
    assert!(line.contains(name), "expected {name} on {line:?}");
    line
}

/// Text frames use the dot icon's fallback.
const MODIFIED: char = '●';

fn mark_after(h: &Harness, name: &str) -> Option<char> {
    let line = mode_line_of(h, name);
    let at = line.find(name)? + name.len();
    line[at..].strip_prefix(' ')?.chars().next()
}
