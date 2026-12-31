// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Parsing proposal diffs with ned-git lets them share the checkpoint review model.

use std::fmt::Write as _;

use ned_git::diff_model::rediff;
use ned_git::parse::diff::{DiffSet, parse_file};
use ned_git::patch::file_header;
use ned_text::Text;

pub const CONTEXT: u32 = 3;

/// A new empty file is a change even though it has no hunks.
pub fn diff(path: &str, old: &Text, new: &Text, new_file: bool) -> DiffSet {
    let hunks = rediff(old, new, Some(CONTEXT));
    if hunks.is_empty() && !(new_file && new.is_empty()) {
        return DiffSet::default();
    }
    let mut out = file_header(path, new_file);
    for hunk in &hunks {
        let ((old_start, old_count), (new_start, new_count)) = (hunk.old, hunk.new);
        let _ = writeln!(out, "@@ -{old_start},{old_count} +{new_start},{new_count} @@");
        out.push_str(&hunk.body);
    }
    DiffSet {
        files: vec![parse_file(out.into_bytes().into())],
        truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use ned_git::parse::diff::{FileStatus, LineKind};

    use super::*;
    use crate::review::model::{Side, side, splice};

    #[test]
    fn a_new_file_and_a_missing_line_feed_are_written_as_git_writes_them() {
        let d = diff("new.txt", &Text::default(), &Text::from("a\nb"), true);
        let file = &d.files[0];
        assert_eq!(file.status, FileStatus::New);
        assert_eq!(file.hunks[0].old, (0, 0));
        assert_eq!(file.hunks[0].new, (1, 2));
        let kinds: Vec<LineKind> = file.hunk_lines(&file.hunks[0]).map(|l| l.kind).collect();
        assert_eq!(kinds, [LineKind::Added, LineKind::Added, LineKind::NoNewline]);
        let d = diff("f", &Text::from("x\ny"), &Text::from("x\ny\nz\n"), false);
        let file = &d.files[0];
        assert_eq!(
            crate::review::model::joined(&side(file, &file.hunks[0], Side::Old)),
            "x\ny"
        );
        assert_eq!(
            crate::review::model::joined(&side(file, &file.hunks[0], Side::New)),
            "x\ny\nz\n"
        );
    }

    #[test]
    fn splicing_every_hunk_gives_the_new_text() {
        let cases = [
            ("a\nb\nc\n", "a\nB\nc\n"),
            ("", "fresh\n"),
            ("only\n", ""),
            ("x\ny", "x\ny\n"),
            (
                "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n",
                "0\n1\n2\n3\n4\n5\n7\n8\n9\n10\n11\n12\n13",
            ),
        ];
        for (old, new) in cases {
            let base = Text::from(old);
            let d = diff("f", &base, &Text::from(new), old.is_empty());
            let file = &d.files[0];
            assert_eq!(
                splice(&base, file, |_, h| Some(side(file, h, Side::New))),
                new,
                "{old:?} → {new:?}"
            );
            assert_eq!(splice(&base, file, |_, _| None), old);
        }
        assert!(diff("f", &Text::from("same\n"), &Text::from("same\n"), false).is_empty());
        let empty = diff("f", &Text::default(), &Text::default(), true);
        assert_eq!(empty.files[0].status, FileStatus::New);
        assert!(empty.files[0].hunks.is_empty());
        assert!(diff("f", &Text::default(), &Text::default(), false).is_empty());
        // An unsaved buffer can have text before its file exists.
        assert!(diff("f", &Text::from("same\n"), &Text::from("same\n"), true).is_empty());
    }
}
