// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Test vectors from `adh-consult-project-file-pivot` and `adh--pcre-to-emacs-regexp`
//! (consult 20261004.957), adapted to Rust regex syntax.
//! `input::REFINE`, written `\u{1f}` here, joins the query and the filter.

use ned_complete::pivot::{CarryMode, carry};

const VECTORS: [(&str, &str, &str); 7] = [
    ("defun foo -tlisp\u{1f}bar", "Rg", "defun foo bar"),
    ("(?<!x)make_string\\d+ -- -x\u{1f}y", "Rg", "make_string\\d+ -x y"),
    ("a|b (c) -e rs", "Fd", "a|b (c)"),
    ("plain words", "Fd", "plain words"),
    ("foo \"bar -x\u{1f}", "Rg", "foo \"bar"),
    ("./src main\u{1f}test", "Fd", "./src main test"),
    ("x\u{1f}", "Locate", "x"),
];

#[test]
fn the_seven_vectors_carry_terms_and_filter() {
    for (input, prompt, carried) in VECTORS {
        assert_eq!(
            carry(input, true, CarryMode::AsyncTerms),
            carried,
            "{input:?} from a {prompt} prompt"
        );
    }
}
