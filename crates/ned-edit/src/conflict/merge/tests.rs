// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_text::{AnchorTree, ChangeSet};

use super::*;

const BASE: &str =
    "use std::io;\n\nfn main() {\n    println!(\"Hello\");\n}\n\nfn helper() -> u32 {\n    1\n}\n";
const OURS: &str =
    "use std::io;\n\nfn main() {\n    println!(\"bbbbb\");\n}\n\nfn helper() -> u32 {\n    2\n}\n";
const THEIRS: &str = "use std::fmt;\nuse std::io;\n\nfn main() {\n    println!(\"aaaaa\");\n}\n\nfn helper() -> u32 {\n    3\n    4\n}\n";
const RESULT: &str = "use std::fmt;\nuse std::io;\n\nfn main() {\n<<<<<<< HEAD\n    println!(\"bbbbb\");\n||||||| base\n    println!(\"Hello\");\n=======\n    println!(\"aaaaa\");\n>>>>>>> topic\n}\n\nfn helper() -> u32 {\n<<<<<<< HEAD\n    2\n||||||| base\n    1\n=======\n    3\n    4\n>>>>>>> topic\n}\n";

#[test]
fn each_conflict_finds_its_lines_in_both_panes() {
    let (ours, theirs) = (Text::from(OURS), Text::from(THEIRS));
    let found = found(
        &Text::from(RESULT),
        [&ours, &theirs],
        &Text::from(BASE),
        7,
        &CancelToken::detached(),
    )
    .expect("found");
    let lines: Vec<[Range<u32>; 2]> = found.conflicts.iter().map(|(_, lines)| lines.clone()).collect();
    // Ours has no `use std::fmt;`: its lines sit one higher than theirs.
    assert_eq!(lines, [[3..4, 4..5], [7..8, 8..10]]);
    assert_eq!(
        found.changed,
        [
            vec![Hunk { a: 3..4, b: 3..4 }, Hunk { a: 7..8, b: 7..8 }],
            vec![
                Hunk { a: 0..0, b: 0..1 },
                Hunk { a: 3..4, b: 4..5 },
                Hunk { a: 7..8, b: 8..10 }
            ]
        ],
        "each pane's changes against the base, the one merged cleanly too"
    );
}

#[test]
fn taking_a_pane_does_not_replace_a_block_that_became_ambiguous() {
    let text = "<<< HEAD\nTitle\n===\nmore\n===\ntheirs\n>>> topic\n";
    assert_eq!(plan(text, "ours\n", "theirs\n", 3), None);
}

#[test]
fn a_bound_inside_a_hunk_takes_the_hunk_and_lines_inserted_at_a_bound_stay_out() {
    let hunks = [Hunk { a: 2..4, b: 2..3 }, Hunk { a: 6..6, b: 5..7 }];
    assert_eq!(map_lines(&hunks, &(0..2)), 0..2, "before every hunk");
    assert_eq!(
        map_lines(&hunks, &(3..5)),
        2..4,
        "from inside the first hunk: the whole of it"
    );
    assert_eq!(map_lines(&hunks, &(4..6)), 3..5, "after it, before the insertion");
    assert_eq!(map_lines(&hunks, &(6..7)), 7..8, "after the insertion");
    assert_eq!(
        map_lines(&hunks, &(6..6)),
        7..7,
        "an empty range: the insertion stays before it"
    );
}

fn held_after(held: Range<usize>, at: Range<usize>, put: &str) -> String {
    let mut text = Text::from("line 1\nline 2\nline 3\n");
    let mut anchors = AnchorTree::new();
    let start = anchors.create(held.start, Gravity::Left);
    let ends = [Gravity::Left, Gravity::Right].map(|g| anchors.create(held.end, g));
    let mut change = ChangeSet::builder(text.len());
    change.replace(at, put);
    let change = change.build();
    change.apply(&mut text);
    anchors.apply(&change);
    let start = anchors.pos(start).expect("start");
    let end = end_of(&text, start, ends.map(|a| anchors.pos(a).expect("end")));
    text.slice(start..end).to_cow().into_owned()
}

#[test]
fn text_typed_after_a_conflict_stays_out_and_what_takes_its_place_stays_in() {
    let resolved = 7..14;
    assert_eq!(
        held_after(resolved.clone(), 14..14, "TYPED "),
        "line 2\n",
        "typed at the next line's start"
    );
    assert_eq!(
        held_after(resolved.clone(), 14..14, "new\n"),
        "line 2\n",
        "a line opened or pasted there"
    );
    assert_eq!(
        held_after(resolved.clone(), 9..9, "x"),
        "lixne 2\n",
        "typed inside it"
    );
    assert_eq!(
        held_after(resolved.clone(), 7..14, "ours\ntheirs\n"),
        "ours\ntheirs\n",
        "its whole place taken: a `C`, a menu key, an undo"
    );
    assert_eq!(held_after(resolved.clone(), 7..14, ""), "", "taken by nothing");
    assert_eq!(
        held_after(resolved, 7..14, "x"),
        "",
        "replaced by a part of the next line"
    );
    let empty = 7..7;
    assert_eq!(
        held_after(
            empty.clone(),
            7..7,
            "<<<<<<< HEAD\nours\n=======\n>>>>>>> topic\n"
        ),
        "<<<<<<< HEAD\nours\n=======\n>>>>>>> topic\n",
        "an empty one's conflict put back by an undo"
    );
    assert_eq!(
        held_after(empty, 7..7, "TYPED "),
        "",
        "typed at an empty one's place: the next line's"
    );
}

fn typed_into(held: Range<usize>, at: usize, typed: &str) -> String {
    let mut text = Text::from("line 1\nline 2\nline 3\n");
    let mut anchors = AnchorTree::new();
    let start = anchors.create(held.start, Gravity::Left);
    let ends = [Gravity::Left, Gravity::Right].map(|g| anchors.create(held.end, g));
    let bounds = |anchors: &AnchorTree| {
        let at = anchors.pos(start).expect("start");
        (at, ends.map(|a| anchors.pos(a).expect("end")))
    };
    for (n, c) in typed.char_indices() {
        let mut change = ChangeSet::builder(text.len());
        change.replace(at + n..at + n, c.encode_utf8(&mut [0; 4]));
        let change = change.build();
        change.apply(&mut text);
        anchors.apply(&change);
        let (from, held) = bounds(&anchors);
        for (a, to) in ends.into_iter().zip(settled(&text, from, held)) {
            anchors.set(a, to);
        }
    }
    let (from, held) = bounds(&anchors);
    text.slice(from..end_of(&text, from, held)).to_cow().into_owned()
}

#[test]
fn a_line_typed_in_an_empty_conflicts_place_is_its_own_and_other_typing_the_next_lines() {
    assert_eq!(
        typed_into(7..7, 7, "line 2 by hand\n"),
        "line 2 by hand\n",
        "a line typed where it was"
    );
    assert_eq!(
        typed_into(7..7, 7, "TYPED "),
        "",
        "typed at the next line's start"
    );
    assert_eq!(
        typed_into(7..14, 14, "new\n"),
        "line 2\n",
        "a line typed after one that holds lines"
    );
    assert_eq!(
        typed_into(7..14, 7, "new\n"),
        "new\nline 2\n",
        "and before its first"
    );
}

#[test]
#[expect(clippy::single_range_in_vec_init, reason = "a file with one conflict left")]
fn each_conflict_of_the_view_holds_the_file_conflict_its_lines_meet_in_order() {
    assert_eq!(held(&[4..5, 8..15], &[8..15]), [None, Some(0)]);
    assert_eq!(
        held(&[4..20, 4..20], &[4..9, 13..20]),
        [Some(0), Some(1)],
        "a paste over both undone: both held all of it, each takes its own, in order"
    );
    assert_eq!(
        held(&[4..4, 4..9], &[4..9]),
        [None, Some(0)],
        "a conflict deleted whole holds nothing, not the next one's"
    );
    assert_eq!(
        held(&[0..4, 4..9], &[4..9]),
        [None, Some(0)],
        "one that ends where the next starts"
    );
    assert_eq!(held(&[0..2, 5..6], &[]), [None, None], "none left");
    assert_eq!(
        held(&[4..4, 8..15, 20..27], &[2..7, 9..16, 20..27]),
        [Some(0), Some(1), Some(2)],
        "markers put back beside an emptied place (a revert's diff): the one left between matched ones"
    );
    assert_eq!(
        held(&[4..4, 20..27], &[2..7, 9..16, 20..27]),
        [None, Some(2)],
        "two of the file's for one of the view's: neither"
    );
}
