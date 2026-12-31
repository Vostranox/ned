// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use super::*;

#[test]
fn marker_lines_choose_no_version() {
    let c = &find("<<<<<<< HEAD\nours\n||||||| base\nold\n=======\ntheirs\n>>>>>>> topic\n").conflicts[0];
    let parts: Vec<Option<Keep>> = (0..7).map(|line| c.part_at(line)).collect();
    assert_eq!(
        parts,
        [
            None,
            Some(Keep::Ours),
            None,
            Some(Keep::Base),
            None,
            Some(Keep::Theirs),
            None
        ],
        "a marker line keeps nothing"
    );
}
