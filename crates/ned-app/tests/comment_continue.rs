// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use ned_app::headless::Harness;
use ned_base::ViewId;
use ned_text::{Selection, SelectionSet};

/// `text` without its `|`s, and the positions of the `|`s in it.
fn cursors(text: &str) -> (String, Vec<usize>) {
    let mut heads = Vec::new();
    let mut plain = String::new();
    for (i, piece) in text.split('|').enumerate() {
        if i > 0 {
            heads.push(plain.len());
        }
        plain.push_str(piece);
    }
    (plain, heads)
}

fn view(h: &mut Harness) -> ViewId {
    h.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("a frame");
        ed.focused_view(frame).expect("a window")
    })
}

fn visit(name: &str, text: &str) -> Harness {
    let (plain, heads) = cursors(text);
    let mut h = common::harness_with(&[(name, &plain)]);
    h.keys(&format!("C-x C-f {name} RET"));
    let view = view(&mut h);
    h.update(|cx| {
        let sels = &mut cx.editor().views[view].sels;
        *sels = SelectionSet::new(heads[0]);
        sels.extend(heads[1..].iter().map(|&head| Selection::at(head)));
    });
    h.settle();
    h
}

fn shown(h: &mut Harness, name: &str) -> String {
    let mut text = h.buffer(name);
    let view = view(h);
    let heads: Vec<usize> = h.update(|cx| {
        cx.editor().views[view]
            .sels
            .as_slice()
            .iter()
            .map(|sel| sel.head)
            .collect()
    });
    for head in heads.into_iter().rev() {
        text.insert(head, '|');
    }
    text
}

#[test]
fn continuing_comments_at_one_or_more_cursors_is_one_undo_step() {
    for (before, after) in [
        ("/** | */\nint x;\n", "/**\n * |\n */\nint x;\n"),
        (
            "/*\n * a|\n */\nint x;\n    /*\n     * b|\n     */\n",
            "/*\n * a\n * |\n */\nint x;\n    /*\n     * b\n     * |\n     */\n",
        ),
    ] {
        let mut h = visit("main.c", before);
        h.keys("RET").settle();
        assert_eq!(shown(&mut h, "main.c"), after);
        h.keys("C-/").settle();
        assert_eq!(h.buffer("main.c"), cursors(before).0, "one undo step");
    }
}
