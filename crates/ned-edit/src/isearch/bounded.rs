// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Start each search on the core. The CPU pool continues unfinished searches.

use super::*;

/// The keystroke budget includes time already spent handling the key.
/// Searches never wrap: isearch wraps by searching again from the other end.
pub fn step(
    searcher: &Searcher,
    memo: &FailMemo,
    text: &Text,
    from: Pos,
    forward: bool,
    key: Instant,
) -> Result<Outcome, SearchError> {
    if memo.fails(text, searcher.pattern(), from, direction(forward), false) {
        return Ok(Outcome::NotFound);
    }
    let limit = StepLimit::keystroke(key);
    let decided = if forward {
        searcher.find_next(text, from, false, limit)?
    } else {
        searcher.find_prev(text, from, false, limit)?
    };
    Ok(match decided {
        Step::Found(hit) => Outcome::Found(hit),
        Step::NotFound => Outcome::NotFound,
        Step::Continue(search) => Outcome::Pending(search),
    })
}

pub(super) fn direction(forward: bool) -> Direction {
    if forward {
        Direction::Forward
    } else {
        Direction::Backward
    }
}

pub(crate) fn bounded_step(
    searcher: &Searcher,
    memo: &FailMemo,
    text: &Text,
    (from, forward): (Pos, bool),
    bound: &Range<Pos>,
    key: Instant,
) -> Result<Outcome, SearchError> {
    let from = from.clamp(bound.start, bound.end);
    if memo.fails(text, searcher.pattern(), from, direction(forward), false) {
        return Ok(Outcome::NotFound);
    }
    let range = if forward {
        from..bound.end
    } else {
        bound.start..from
    };
    let mut search = searcher.search_within(text, range, direction(forward));
    Ok(match search.step_interruptible(StepLimit::keystroke(key))? {
        Progress::Found(hit) => Outcome::Found(hit),
        Progress::NotFound => Outcome::NotFound,
        Progress::Pending => Outcome::Pending(search),
    })
}

/// Recheck both ends of a moved hit. Reused hits omit capture groups.
pub(crate) fn still_matches(
    searcher: &Searcher,
    text: &Text,
    range: &Range<Pos>,
    limit: Pos,
    changes: &ChangeSet,
) -> Result<Outcome, SearchError> {
    if range.end > limit {
        return Ok(Outcome::NotFound);
    }
    if edited_later(searcher, text, range, changes) {
        return Ok(Outcome::Found(Hit {
            range: range.clone(),
            groups: Vec::new(),
            wrapped: false,
        }));
    }
    matches_at(searcher, text, range, limit)
}

/// For line-local patterns, edits on later lines cannot affect the match or its groups.
pub(crate) fn edited_later(
    searcher: &Searcher,
    text: &Text,
    range: &Range<Pos>,
    changes: &ChangeSet,
) -> bool {
    // The line break itself must be unchanged in both snapshots.
    searcher.line_reach() == Some(0)
        && changes
            .edits()
            .first()
            .is_some_and(|first| text.line_of(first.at.start) > text.line_of(range.end))
}

pub(crate) fn matches_at(
    searcher: &Searcher,
    text: &Text,
    range: &Range<Pos>,
    limit: Pos,
) -> Result<Outcome, SearchError> {
    let checked = bounded_step(
        searcher,
        &FailMemo::default(),
        text,
        (range.start, true),
        &(0..limit),
        Instant::now(),
    )?;
    Ok(match checked {
        Outcome::Found(hit) if &hit.range != range => Outcome::NotFound,
        other => other,
    })
}
