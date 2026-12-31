// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! If a form feed breaks a line, check whether another crate enabled ropey's `unicode_lines`.
//! Cargo unifies features across crates, so later line numbers would disagree with the compiler.

use ned_base::ColumnUnit;
use ned_text::Text;

#[test]
fn crlf_is_one_break_and_the_cr_belongs_to_it() {
    let t = Text::from("ab\r\ncd\r\n");
    assert_eq!(t.line_count(), 2);
    assert_eq!(t.line_range(0), 0..2);
    assert_eq!(t.line_range(1), 4..6);
    assert_eq!(t.line_of(2), 0, "the CR is on the line it ends");
    assert_eq!(t.line_of(3), 0, "and so is the LF");
    assert_eq!(t.line_of(4), 1);
    assert_eq!(
        t.to_line_col(3, ColumnUnit::Display { tab: 4 }),
        (0, 2),
        "the break takes no cells"
    );
    assert_eq!(
        t.from_line_col(0, 9, ColumnUnit::Char),
        2,
        "columns clamp before the break"
    );
}

#[test]
fn the_line_after_a_final_newline_is_not_counted() {
    for (text, lines) in [
        ("", 0),
        ("x", 1),
        ("x\n", 1),
        ("x\ny", 2),
        ("x\ny\n", 2),
        ("\n", 1),
        ("\n\n", 2),
    ] {
        assert_eq!(Text::from(text).line_count(), lines, "{text:?}");
    }
    for text in ["x\ny\n", "ab\r\ncd\n"] {
        let t = Text::from(text);
        let end = text.len();
        assert_eq!(t.line_of(end), 2, "after the final LF in {text:?}");
        for line in [2, 9] {
            assert_eq!(t.line_range(line), end..end, "line {line} in {text:?}");
        }
    }
    let t = Text::from("x\ny");
    assert_eq!(
        t.line_of(t.len()),
        1,
        "without a final LF the end is on the last line"
    );
}

#[test]
fn ff_vt_nel_ls_ps_and_a_lone_cr_are_not_breaks() {
    for brk in ['\u{0c}', '\u{0b}', '\u{85}', '\u{2028}', '\u{2029}', '\r'] {
        let text = format!("a{brk}b{brk}c\nd");
        let t = Text::from(text.as_str());
        assert_eq!(t.line_count(), 2, "{brk:?} broke a line");
        assert_eq!(t.line_range(0), 0..text.find('\n').unwrap());
        assert_eq!(t.rope().len_lines(), 2, "ropey's own count agrees");
    }
    assert_eq!(Text::from("a\r").line_range(0), 0..2, "a final CR is text");
}
