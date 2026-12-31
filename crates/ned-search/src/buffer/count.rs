// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::Range;

use ned_base::{CancelToken, Pos};
use ned_text::Text;

use super::find::{SearchError, Searcher};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Count {
    pub total: usize,
    /// Number of matches starting at or before `current` (its 1-based index).
    pub index: Option<usize>,
}

/// Highlighting runs synchronously, so even unbounded matches must fit inside `visible`.
pub fn highlight(
    searcher: &Searcher,
    text: &Text,
    visible: Range<Pos>,
) -> Result<Vec<Range<Pos>>, SearchError> {
    let mut out = Vec::new();
    searcher.for_each_within(text, visible, |m| out.push(m))?;
    Ok(out)
}

pub fn count(
    searcher: &Searcher,
    text: &Text,
    current: Option<Pos>,
    cancel: &CancelToken,
) -> Result<Count, SearchError> {
    let (mut total, mut before) = (0, 0);
    searcher.for_each(text, 0..text.len() + 1, cancel, |m| {
        total += 1;
        if current.is_some_and(|c| m.start <= c) {
            before += 1;
        }
    })?;
    Ok(Count {
        total,
        index: current.map(|_| before),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regex::{CaseMode, Context, Pattern, Syntax};

    #[test]
    fn the_highlight_searches_only_the_visible_text() {
        // Both unbounded and backtracking patterns need the visible bound. A full scan can exhaust
        // the backtrack limit on the second pattern.
        let mut big = "a b\n".repeat(1 << 20);
        big.insert_str(8, "foo  bar the the end\n");
        let text = Text::from(big.as_str());
        let visible = 0..64;
        for (pattern, want) in [(r"foo\s+bar", 8..16), (r"\b(\w+)\s+\1\b", 17..24)] {
            let p = Pattern::compile(pattern, Syntax::Ned, CaseMode::Exact, Context::Buffer).unwrap();
            let s = Searcher::new(&p).unwrap();
            assert_eq!(
                highlight(&s, &text, visible.clone()).unwrap(),
                [want],
                "{pattern}"
            );
        }
        let s = Searcher::new(&Pattern::isearch("a b", false, CaseMode::Smart)).unwrap();
        assert_eq!(highlight(&s, &text, 0..3).unwrap(), vec![0..3]);
        assert!(highlight(&s, &text, 0..2).unwrap().is_empty());
    }
}
