// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::cell::RefCell;
use std::rc::Rc;

use common::TestCore;
use ned_base::BufferId;
use ned_core::buffer::BufferSpec;
use ned_core::buffer::external::{self, ExternalApplyHook};
use ned_core::buffer::lifecycle::{KeepUnsaved, keep_all_unsaved, unsaved_copy};
use ned_core::cx::Cx;
use ned_core::registry::{OwnerClass, Registrar};
use ned_text::{PreparedChange, Text};

fn words(text: &Text) -> String {
    text.slice(0..text.len()).to_string()
}

struct Sides(RefCell<Vec<(&'static str, String)>>);

impl Sides {
    fn note(&self, cx: &mut Cx<'_>, b: BufferId, side: &'static str) {
        let text = words(cx.editor().buffers.get(b).expect("the buffer").text());
        self.0.borrow_mut().push((side, text));
    }
}

impl ExternalApplyHook for Sides {
    fn before(&self, cx: &mut Cx<'_>, b: BufferId) {
        self.note(cx, b, "before");
    }

    fn after(&self, cx: &mut Cx<'_>, b: BufferId) {
        self.note(cx, b, "after");
    }
}

#[test]
fn an_external_change_runs_between_the_hooks_and_a_stale_one_only_before() {
    let t = TestCore::new();
    let sides = Rc::new(Sides(RefCell::default()));
    common::update(&t, |cx| {
        let unit = cx.editor().units.open("test.lua");
        Registrar::new(cx.editor(), unit, OwnerClass::User).external_apply(sides.clone());
    });
    t.core
        .update(|cx| {
            let b = cx.editor().buffers.by_name("scratch").expect("scratch");
            let buffer = cx.editor().buffers.get(b).expect("the buffer");
            let (base, at) = (buffer.text().clone(), buffer.version());
            let made = |new: &str| PreparedChange::from_text(&base, at, Text::from(new));
            let applied = external::apply(cx, b, made("one\n")).expect("the buffer is there");
            assert_eq!(applied.map(|(text, _)| words(&text)), Some("one\n".to_owned()));
            let stale = external::apply(cx, b, made("two\n")).expect("the buffer is there");
            assert!(stale.is_none(), "made for another version");
        })
        .expect("the editor is free");
    let seen = sides.0.borrow();
    let seen: Vec<(&str, &str)> = seen.iter().map(|(side, text)| (*side, text.as_str())).collect();
    assert_eq!(seen, [("before", ""), ("after", "one\n"), ("before", "one\n")]);
}

/// Keep both operations in one update so the kill sees an open transaction.
#[test]
fn a_kill_keeps_unsaved_text_that_is_not_committed_yet() {
    let t = TestCore::new();
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let asked = keep_all_unsaved(ed);
            let b = ed.create_buffer(BufferSpec::scratch("side"));
            let keep = KeepUnsaved(|ed, b| {
                if let Some(side) = ed.buffers.get(b).filter(|b| b.modified()) {
                    let spec = BufferSpec::scratch("copy").with_text(side.text().clone());
                    let version = side.version();
                    unsaved_copy(ed, b, version, spec);
                }
            });
            ed.buffers.get_mut(b).expect("the buffer").ext.insert(keep);
            cx.edit(b).expect("editable").insert(0, "typed").expect("insert");
            let ed = cx.editor();
            ed.kill_buffer(b);
            assert!(ed.buffers.get(b).is_none());
            assert_ne!(keep_all_unsaved(ed), asked, "exit must still see the new draft");
            let copy = ed.buffers.by_name("copy").expect("the copy");
            let text = ed.buffers.get(copy).expect("the copy").text();
            assert_eq!(text.slice(0..text.len()).to_cow(), "typed");
            cx.edit(copy)
                .expect("editable")
                .insert(0, "first")
                .expect("insert");
            let asked = keep_all_unsaved(cx.editor());
            cx.edit(copy)
                .expect("editable")
                .insert(0, "second")
                .expect("insert");
            assert_ne!(keep_all_unsaved(cx.editor()), asked, "a later edit of the draft");
        })
        .expect("the editor is free");
}
