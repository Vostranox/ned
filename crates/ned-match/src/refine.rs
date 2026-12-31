// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Reuse a cached query only when its survivors include every possible new match.
//! Even appending a letter can broaden a negation (`!tes` admits `tea`, which `!te` rejects).

use std::cmp::Reverse;
use std::sync::Arc;

use crate::frecency::PostRules;
use crate::pattern::{Case, Pattern, Query, Style};
use crate::snapshot::ChunkResult;

pub(crate) const CACHE: usize = 8;

/// Results cover a prefix of the store in storage order, regardless of display order.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) pattern: Arc<Pattern>,
    pub(crate) rules: Arc<PostRules>,
    pub(crate) results: Vec<ChunkResult>,
}

impl Entry {
    fn survivors(&self) -> usize {
        self.results.iter().map(|r| r.survivors.len()).sum()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Start {
    Hit(usize),
    /// The ancestor's cache index and the remaining step indices in the new pattern.
    Ancestor(usize, Vec<usize>),
    Scratch,
}

/// Entries run from oldest to newest, with the current query last.
#[derive(Debug, Default)]
pub(crate) struct Cache {
    entries: Vec<Entry>,
}

impl Cache {
    pub(crate) fn find(&self, query: &Query) -> Option<usize> {
        self.entries
            .iter()
            .rposition(|entry| entry.pattern.query() == query)
    }

    /// Prefer an exact hit, then the ancestor with the least work. `uncovered(n)` counts items after
    /// the first `n` chunks that must be matched from scratch. Newer entries win ties.
    pub(crate) fn start(&self, pattern: &Pattern, uncovered: impl Fn(usize) -> usize) -> Start {
        if let Some(hit) = self.find(pattern.query()) {
            return Start::Hit(hit);
        }
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(k, entry)| {
                refinement(&entry.pattern, pattern).map(|steps| {
                    let work = entry.survivors() + uncovered(entry.results.len());
                    (work, k, steps)
                })
            })
            .min_by_key(|(work, k, _)| (*work, Reverse(*k)))
            .map_or(Start::Scratch, |(_, k, steps)| Start::Ancestor(k, steps))
    }

    pub(crate) fn get(&self, k: usize) -> &Entry {
        &self.entries[k]
    }

    /// Once any chunks are covered, empty entries cannot save a scan.
    pub(crate) fn insert(&mut self, entry: Entry) {
        let covers = !entry.results.is_empty();
        self.entries.retain(|old| {
            old.pattern.query() != entry.pattern.query() && (!covers || !old.results.is_empty())
        });
        if self.entries.len() == CACHE {
            self.entries.remove(0);
        }
        self.entries.push(entry);
    }

    pub(crate) fn current(&self) -> Option<&Entry> {
        self.entries.last()
    }

    pub(crate) fn current_mut(&mut self) -> Option<&mut Entry> {
        self.entries.last_mut()
    }

    /// Discard results from the first rebuilt chunk onwards so each entry still covers a prefix.
    pub(crate) fn truncate(&mut self, first: usize) {
        for entry in &mut self.entries {
            entry.results.truncate(first);
        }
    }

    /// The first or last annotation changes whether `&` filters any chunk.
    pub(crate) fn annotations_changed(&mut self) {
        for entry in &mut self.entries {
            if entry.pattern.has_annotation_components() {
                entry.results.clear();
            }
        }
    }

    /// Sorting rebuilds chunks, so even the current query must be rematched.
    pub(crate) fn restart(&mut self) {
        let current = self.entries.pop();
        self.entries.clear();
        if let Some(mut current) = current {
            current.results.clear();
            self.entries.push(current);
        }
    }
}

/// Returns the step indices to run on the old survivors, in the new pattern's evaluation order.
/// A switch to exact case requires rechecking even unchanged components.
pub(crate) fn refinement(old: &Pattern, new: &Pattern) -> Option<Vec<usize>> {
    let (before, after) = (old.query(), new.query());
    if after.components().len() < before.components().len() {
        return None;
    }
    let recheck = match (before.case(), after.case()) {
        (a, b) if a == b => false,
        (Case::Fold, Case::Exact) if (0..before.components().len()).all(|k| folds_wider(old, new, k)) => true,
        _ => return None,
    };
    let mut steps = Vec::new();
    for k in 0..after.components().len() {
        let unchanged = match before.components().get(k) {
            None => false,
            Some(_) if old.step_of(k).is_some() && new.step_of(k).is_none() => return None,
            Some(component) if *component == after.components()[k] => true,
            Some(_) if stricter(old, new, k) => false,
            Some(_) => return None,
        };
        if recheck || !unchanged {
            steps.extend(new.step_of(k));
        }
    }
    steps.sort_unstable();
    Some(steps)
}

/// Folding can narrow matches. `[^a]` also rejects `A`.
fn folds_wider(old: &Pattern, new: &Pattern, k: usize) -> bool {
    let component = &old.query().components()[k];
    if component.annotation {
        // Annotations are rechecked on the survivors. A dialect can change or drop the
        // annotation step in exact case, so the literal must survive both translations.
        return !component.negated && old.is_plain(k) && new.is_plain(k);
    }
    if old.step_of(k).is_none() {
        return true;
    }
    !component.negated
        && match component.style {
            Style::Literal | Style::Prefix | Style::Flex | Style::Initialism => true,
            // A translation of the exact case can admit what the folded literal rejected.
            Style::Default | Style::CharFold => old.is_plain(k) && new.is_plain(k),
            Style::RegexpEnd => false,
        }
}

fn stricter(old: &Pattern, new: &Pattern, k: usize) -> bool {
    let (before, after) = (&old.query().components()[k], &new.query().components()[k]);
    if before.style != after.style || before.predicate || after.predicate {
        return false;
    }
    let plain = old.is_plain(k) && new.is_plain(k);
    match before.style {
        Style::Default | Style::Literal | Style::CharFold => {
            plain && after.text.contains(before.text.as_str())
        }
        Style::Prefix => after.text.starts_with(before.text.as_str()),
        Style::Flex | Style::Initialism => subsequence(&before.text, &after.text),
        Style::RegexpEnd => false,
    }
}

fn subsequence(short: &str, long: &str) -> bool {
    let mut rest = long.chars();
    short.chars().all(|c| rest.any(|d| d == c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::PatternConfig;

    #[test]
    fn a_step_lost_in_translation_cannot_constrain_the_new_query() {
        use crate::{Dialect, Translation};
        struct Fold;
        impl Dialect for Fold {
            fn regexp(&self, _: &str, _: Case) -> Option<Translation> {
                None
            }
            fn char_fold(&self, _: &str, case: Case) -> Option<Translation> {
                (case == Case::Exact).then(|| Translation::Regex("[".into()))
            }
        }
        let config = PatternConfig {
            dialect: Some(Arc::new(Fold)),
            ..PatternConfig::default()
        };
        let old = Pattern::compile("%a", &config);
        let new = Pattern::compile("%a X", &config);
        assert!(!old.is_match("X") && new.is_match("X"));
        assert_eq!(refinement(&old, &new), None);

        let old = Pattern::compile("&%a", &config);
        let new = Pattern::compile("&%a X", &config);
        assert!(!old.matches_annotation(Some("b")) && new.matches_annotation(Some("b")));
        assert_eq!(refinement(&old, &new), None);
    }

    #[test]
    fn an_exact_translation_wider_than_the_folded_literal_does_not_refine() {
        use crate::{Dialect, Translation};
        struct Accents;
        impl Dialect for Accents {
            fn regexp(&self, _: &str, _: Case) -> Option<Translation> {
                None
            }
            fn char_fold(&self, _: &str, case: Case) -> Option<Translation> {
                (case == Case::Exact).then(|| Translation::Regex("[aá]".into()))
            }
        }
        let config = PatternConfig {
            dialect: Some(Arc::new(Accents)),
            ..PatternConfig::default()
        };
        let items = ["áX", "aX"];
        let old = Pattern::compile("%a", &config);
        let new = Pattern::compile("%a X", &config);
        assert_eq!(crate::filter(&old, items), [1]);
        assert_eq!(crate::filter(&new, items), [0, 1]);
        assert_eq!(refinement(&old, &new), None);
    }
}
