// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::borrow::Cow;
use std::ops::Range;

use ned_base::{CancelToken, Cancelled, Pos, Version, defer_drop};
pub use ned_text::diff::changed_text;
use ned_text::{ChangeSet, Edit, PreparedChange, Text, line_diff_within};

use crate::edit::{EditError, TxRef};

/// Bound the core's share of a reload to 2 ms. Applying 2048 edits takes about 0.8 ms.
pub const MAX_EDITS: usize = 2048;

/// Only the bounded change goes into the transaction and its history.
pub struct FileChange {
    pub(crate) prepared: PreparedChange,
    /// Map positions through individual edits so cursors and folds between joined edits stay put.
    fine: Option<ChangeSet>,
}

impl FileChange {
    pub(crate) fn reload(
        old: &Text,
        new: &Text,
        version: Version,
        cancel: &CancelToken,
    ) -> Result<Self, Cancelled> {
        let lines = line_diff_within(old, new, cancel)?;
        let changes = bounded(old, &lines, cancel)?;
        let fine = (lines.edits().len() > MAX_EDITS).then(|| {
            let mut fine = ChangeSet::builder(old.len());
            for edit in lines.edits() {
                let (at, text) = trimmed(old, &edit.at, &edit.text);
                fine.replace(at, text);
            }
            fine.build()
        });
        Ok(Self::new(old, version, changes, fine))
    }

    pub(super) fn new(old: &Text, version: Version, changes: ChangeSet, fine: Option<ChangeSet>) -> Self {
        Self {
            prepared: PreparedChange::from_edits(old, version, changes),
            fine,
        }
    }

    pub(crate) fn apply(self, tx: &mut TxRef<'_>) -> Result<(), EditError> {
        let applied = tx.apply_prepared(self.prepared);
        if let Some(fine) = self.fine {
            if applied.is_ok() {
                tx.flush_through(&fine);
            }
            defer_drop(fine);
        }
        applied
    }
}

/// Trim unchanged ends of each replacement to preserve cursor positions on changed lines.
/// Joined edits also replace the unchanged text between them.
pub fn reload_change(old: &Text, new: &Text, cancel: &CancelToken) -> Result<ChangeSet, Cancelled> {
    bounded(old, &line_diff_within(old, new, cancel)?, cancel)
}

fn bounded(old: &Text, lines: &ChangeSet, cancel: &CancelToken) -> Result<ChangeSet, Cancelled> {
    let edits = lines.edits();
    let group = edits.len().div_ceil(MAX_EDITS).max(1);
    let mut out = ChangeSet::builder(old.len());
    const GROUPS_PER_POLL: usize = 256;
    for (n, run) in edits.chunks(group).enumerate() {
        if n % GROUPS_PER_POLL == 0 {
            cancel.check()?;
        }
        let (at, added) = joined(old, run);
        let (at, text) = trimmed(old, &at, &added);
        if !at.is_empty() || !text.is_empty() {
            out.replace(at, text);
        }
    }
    Ok(out.build())
}

fn trimmed<'a>(old: &Text, at: &Range<Pos>, added: &'a str) -> (Range<Pos>, &'a str) {
    let removed = old.slice(at.clone()).to_cow();
    let (range, text) = changed_text(&removed, added);
    (at.start + range.start..at.start + range.end, text)
}

/// `run` must be nonempty and in ascending order.
fn joined<'e>(old: &Text, run: &'e [Edit]) -> (Range<usize>, Cow<'e, str>) {
    match run {
        [] => (0..0, Cow::Borrowed("")),
        [one] => (one.at.clone(), Cow::Borrowed(&one.text)),
        [first, .., last] => {
            let mut text = String::new();
            for (k, edit) in run.iter().enumerate() {
                text.push_str(&edit.text);
                if let Some(next) = run.get(k + 1) {
                    text.push_str(&old.slice(edit.at.end..next.at.start).to_cow());
                }
            }
            (first.at.start..last.at.end, Cow::Owned(text))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(old: &str, new: &str) -> Vec<(Range<usize>, String)> {
        let (old, new) = (Text::from(old), Text::from(new));
        let cs = reload_change(&old, &new, &CancelToken::never()).expect("never cancelled");
        let mut text = old.clone();
        cs.apply(&mut text);
        assert_eq!(text, new);
        cs.edits()
            .iter()
            .map(|e| (e.at.clone(), e.text.to_string()))
            .collect()
    }

    #[test]
    fn reloads_change_only_the_characters_that_differ() {
        let edits = apply("fn main() {\n    old();\n}\n", "fn main() {\n    new();\n}\n");
        assert_eq!(edits, [(16..19, String::from("new"))]);
        let edits = apply("a\nb\nc\nd\n", "a\nB\nc\nD\n");
        assert_eq!(
            edits,
            [(2..3, String::from("B")), (6..7, String::from("D"))],
            "unchanged lines between changes stay"
        );
        assert_eq!(apply("one\n", "one\ntwo\n"), [(4..4, String::from("two\n"))]);
        assert_eq!(
            apply("é1\n", "é2\n"),
            [(2..3, String::from("2"))],
            "on character boundaries"
        );
        assert_eq!(
            apply("xé\n", "xè\n"),
            [(1..3, String::from("è"))],
            "é and è share their first byte"
        );
        assert!(apply("same\n", "same\n").is_empty());
        assert_eq!(apply("", "new\n"), [(0..0, String::from("new\n"))]);
        assert_eq!(apply("gone\n", ""), [(0..5, String::new())]);
        assert_eq!(
            apply("a\nb", "a\nc"),
            [(2..3, String::from("c"))],
            "no final newline"
        );
    }

    #[test]
    fn many_edits_join_their_neighbours() {
        let lines = |odd: &str| -> String {
            (0..10_000)
                .map(|i| {
                    if i % 2 == 1 {
                        format!("{odd} {i}\n")
                    } else {
                        format!("kept {i}\n")
                    }
                })
                .collect()
        };
        let (old, new) = (lines("old"), lines("new"));
        let edits = apply(&old, &new);
        assert!(
            (2..=MAX_EDITS).contains(&edits.len()),
            "5000 changed lines in {} edits",
            edits.len()
        );
    }
}
