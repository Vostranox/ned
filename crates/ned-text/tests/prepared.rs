// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

mod common;

use common::{change, edit_seeds, text};
use ned_base::Version;
use ned_text::{ChangeSet, PreparedChange, Text, line_diff};
use proptest::prelude::*;

/// Keep the oracle independent of `ChangeSet::apply`.
fn one_by_one(base: &str, cs: &ChangeSet) -> String {
    let mut text = base.to_owned();
    for edit in cs.edits().iter().rev() {
        text.replace_range(edit.at.clone(), &edit.text);
    }
    text
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn a_prepared_change_equals_the_edits_applied_one_by_one(t in text(), seeds in edit_seeds()) {
        let base = Text::from(t.as_str());
        let cs = change(&t, &seeds);
        let prepared = PreparedChange::from_edits(&base, Version(7), cs.clone());
        prop_assert_eq!(prepared.base, Version(7));
        prop_assert_eq!(prepared.result.rope().to_string(), one_by_one(&t, &cs));
        prop_assert_eq!(&prepared.changes, &cs);
        let mut restored = prepared.result.clone();
        prepared.inverse.apply(&mut restored);
        prop_assert_eq!(restored, base);
    }

    #[test]
    fn a_prepared_reload_turns_the_base_into_the_new_text(old in text(), new in text()) {
        let base = Text::from(old.as_str());
        let prepared = PreparedChange::from_text(&base, Version(3), Text::from(new.as_str()));
        let mut text = base.clone();
        let inverse = prepared.changes.apply(&mut text);
        prop_assert_eq!(&text, &prepared.result);
        prop_assert_eq!(text.rope().to_string(), new);
        prop_assert_eq!(&inverse, &prepared.inverse);
        let mut back = prepared.result.clone();
        prepared.inverse.apply(&mut back);
        prop_assert_eq!(back, base);
    }

    #[test]
    fn line_diffs_replace_whole_lines(old in text(), new in text()) {
        let (a, b) = (Text::from(old.as_str()), Text::from(new.as_str()));
        let cs = line_diff(&a, &b);
        let line_start = |p: usize| p == 0 || old.as_bytes()[p - 1] == b'\n';
        for e in cs.edits() {
            prop_assert!(line_start(e.at.start), "{:?} starts inside a line", e.at);
            prop_assert!(e.at.end == old.len() || line_start(e.at.end), "{:?} ends inside a line", e.at);
        }
        prop_assert_eq!(line_diff(&a, &a), ChangeSet::empty(a.len()));
    }
}
