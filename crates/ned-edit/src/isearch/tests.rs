// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use super::*;

fn python(pattern: &str) -> Searcher {
    let p = Pattern::compile(pattern, Syntax::Python, CaseMode::Exact, Context::Buffer).unwrap();
    Searcher::new(&p).unwrap()
}

fn found_by_step(outcome: Result<Outcome, SearchError>) -> Option<Range<Pos>> {
    match outcome {
        Ok(Outcome::Found(hit)) => Some(hit.range),
        _ => None,
    }
}

#[test]
fn a_bound_ends_a_greedy_match_for_the_count_the_steps_and_the_cursors() {
    // Filtering whole-buffer matches by end would drop `abcd` and miss the bounded match `ab`.
    let text = Text::from("xa abcd\n");
    let searcher = python(r"a\w*");
    let mut found = Vec::new();
    searcher
        .for_each_bounded(&text, 0..5, &CancelToken::never(), |m| found.push(m))
        .unwrap();
    assert_eq!(found, vec![1..2, 3..5]);
    let (memo, key) = (FailMemo::default(), Instant::now());
    let step =
        |at, forward| found_by_step(bounded_step(&searcher, &memo, &text, (at, forward), &(0..5), key));
    assert_eq!(step(2, true), Some(3..5), "C-s reaches the cut match");
    assert_eq!(step(5, false), Some(3..5), "and C-r");
    assert_eq!(step(0, true), Some(1..2));
}

#[test]
fn moved_pool_hits_recheck_assertions_and_greedy_ends() {
    let mut edit = ChangeSet::builder(5);
    edit.insert(1, "x");
    let edit = edit.build();
    let moved = map_match(&(1..4), &edit);
    assert_eq!(moved, 2..5);
    let matches =
        |searcher: &Searcher, text: &Text, limit| match still_matches(searcher, text, &moved, limit, &edit)
            .unwrap()
        {
            Outcome::Found(_) => true,
            Outcome::NotFound => false,
            Outcome::Pending(rest) => rest
                .run(&CancelToken::never())
                .unwrap()
                .is_some_and(|h| h.range == moved),
        };
    let word = python(r"\bfoo\b");
    let text = Text::from(" xfoo ");
    assert!(!matches(&word, &text, text.len()));
    let text = Text::from("  foo ");
    assert!(matches(&word, &text, text.len()));
    let greedy = python(r"f\w*");
    let text = Text::from("  foobar");
    assert!(matches(&greedy, &text, 5), "cut at the limit");
    assert!(!matches(&greedy, &text, text.len()));
}

#[test]
fn a_long_lookbehind_check_can_finish_or_be_cancelled() {
    let searcher = python(r"(?<=a)b");
    let text = Text::from(format!("ab{}\nlog", "x".repeat(20_000)).as_str());
    let mut edit = ChangeSet::builder(text.len() - 1);
    edit.insert(3, "x");
    let edit = edit.build();
    let check = || {
        let Outcome::Pending(rest) = still_matches(&searcher, &text, &(1..2), text.len(), &edit).unwrap()
        else {
            panic!("a long line must go to the pool")
        };
        rest
    };
    assert_eq!(check().run(&CancelToken::never()).unwrap().unwrap().range, 1..2);
    let cancel = CancelToken::detached();
    cancel.cancel();
    assert!(matches!(check().run(&cancel), Err(SearchError::Cancelled)));

    let mut append = ChangeSet::builder(text.len() - 3);
    append.insert(text.len() - 3, "log");
    assert!(matches!(
        still_matches(&searcher, &text, &(1..2), text.len(), &append.build()),
        Ok(Outcome::Found(_))
    ));
}

#[test]
fn text_added_on_a_later_line_can_end_a_match_at_the_end_of_the_text() {
    let mut append = ChangeSet::builder(2);
    append.insert(2, "log");
    let append = append.build();
    for (pattern, still) in [(r"x\Z", false), (r"x$", true)] {
        let text = Text::from("x\nlog");
        let pattern = Pattern::compile(pattern, Syntax::Ned, CaseMode::Exact, Context::Buffer).unwrap();
        let searcher = Searcher::new(&pattern).unwrap();
        let checked = still_matches(&searcher, &text, &(0..1), text.len(), &append).unwrap();
        assert_eq!(matches!(checked, Outcome::Found(_)), still, "{pattern:?}");
    }
}

#[test]
fn a_bound_of_many_pieces_counts_each_match_once() {
    // Two pieces exercise the empty `^` match at their shared boundary.
    let text = Text::from("ab cd\n".repeat(5000).as_str());
    let bound = 0..text.len() - 6;
    let mut starts = Vec::new();
    python("^")
        .for_each_bounded(&text, bound.clone(), &CancelToken::never(), |m| {
            starts.push(m.start)
        })
        .unwrap();
    assert_eq!(starts.len(), 5000, "every line start up to the bound's end");
    assert!(starts.windows(2).all(|w| w[0] < w[1]));
    let mut words = 0;
    python(r"\w+")
        .for_each_bounded(&text, bound, &CancelToken::never(), |_| words += 1)
        .unwrap();
    assert_eq!(words, 2 * 4999);
    let mut scan = python("nowhere").search_within(&text, 0..text.len(), Direction::Forward);
    let expired = StepLimit {
        bytes: 1,
        time: Duration::ZERO,
    };
    assert!(matches!(scan.step_interruptible(expired), Ok(Progress::Pending)));
    assert!(scan.run(&CancelToken::never()).unwrap().is_none());
}

fn frame(text: &str) -> Frame {
    Frame {
        query: Query {
            text: text.to_owned(),
            regexp: false,
            case: Case::Smart,
            lax: true,
            syntax: Syntax::Ned,
        },
        forward: true,
        point: 10,
        other_end: Some(7),
        found: Found::Yes,
        wrapped: false,
        error: None,
        origin: 0,
        toggle_origin: None,
        barrier: 0,
        turn_to: None,
        then_wrap: false,
        others: OtherCursors::default(),
    }
}

fn alone(searcher: &Searcher, text: &Text, origins: &[Pos], forward: bool) -> OthersFound {
    origins
        .iter()
        .enumerate()
        .map(|(i, &from)| {
            let found = searcher
                .search(text, from, direction(forward), false)
                .run(&CancelToken::never())
                .unwrap();
            (i, found.map(|hit| hit.range))
        })
        .collect()
}

fn passed(searcher: &Searcher, text: &Text, origins: &[Pos], forward: bool, on_core: bool) -> Passed {
    let order = in_search_order(origins.iter().copied().enumerate().collect(), forward);
    let mut pass = Pass::new(searcher.clone(), text.clone(), forward, order);
    let mut passed = if on_core {
        assert!(pass.on_core(Instant::now() + Duration::from_secs(60)));
        pass.passed
    } else {
        pass.on_pool(&CpuBudget::new(2), &CancelToken::never())
    };
    passed.found.sort_by_key(|&(i, _)| i);
    passed
}

fn cursor_searcher(pattern: &str, regexp: bool) -> Searcher {
    if regexp {
        python(pattern)
    } else {
        frame(pattern).query.searcher().unwrap()
    }
}

fn check_groups(text: &Text, origins: &[Pos], patterns: &[(&str, bool)], apart: usize) {
    for &(pattern, regexp) in patterns {
        let searcher = cursor_searcher(pattern, regexp);
        let order = in_search_order(origins.iter().copied().enumerate().collect(), true);
        let pass = Pass::new(searcher.clone(), text.clone(), true, order);
        let mut passed = pass.on_pool_apart(&CpuBudget::new(4), &CancelToken::never(), apart);
        passed.found.sort_by_key(|&(i, _)| i);
        assert_eq!(
            passed.found,
            alone(&searcher, text, origins, true),
            "{pattern:?}, groups {apart} apart"
        );
        assert_eq!(
            passed.failed_from,
            (pattern == "zq").then_some(0),
            "{pattern:?}, groups {apart} apart"
        );
    }
}

#[test]
fn one_pass_finds_what_each_cursor_would_alone() {
    let text = Text::from("ab x ab\nxx ab\n\nab");
    let origins = [0, 1, 3, 3, 6, 9, 12, 13, 19, 20];
    for (pattern, regexp) in [("ab", false), ("x", false), ("a?b|x", true), ("b\nx", true)] {
        let searcher = cursor_searcher(pattern, regexp);
        for forward in [true, false] {
            let expected = alone(&searcher, &text, &origins, forward);
            for on_core in [true, false] {
                assert_eq!(
                    passed(&searcher, &text, &origins, forward, on_core).found,
                    expected,
                    "{pattern:?} forward {forward} on the core {on_core}"
                );
            }
        }
    }

    let text = Text::from("ab x ab\nxx ab\n\nab zz ab x\n".repeat(8).as_str());
    let origins: Vec<Pos> = (0..=text.len()).step_by(3).collect();
    let patterns = [
        ("ab", false),
        ("zz", false),
        ("zq", false),
        ("a?b|x", true),
        ("b\nx", true),
    ];
    check_groups(&text, &origins, &patterns, 1);
}

#[test]
fn cursors_that_reach_their_group_bound_take_the_next_group_match() {
    // The gap from 50 to 400 KiB forces searches across group boundaries.
    let filler = format!("{}\n", "y".repeat(99));
    let mut text = filler.repeat(6 * 1024);
    for at in [50 << 10, 400 << 10] {
        text.replace_range(at..at + 4, "ab\nx");
    }
    let text = Text::from(text.as_str());
    let origins: Vec<Pos> = (0..=text.len()).step_by(20 << 10).collect();
    let patterns = [("ab", false), ("zq", false), ("b\nx", true)];
    check_groups(&text, &origins, &patterns, 64 << 10);
}

#[test]
fn cancelled_cursor_steps_follow_changes_and_clamp_when_the_log_expires() {
    let mut f = frame("x");
    f.others.undecided = Some(Undecided {
        order: vec![(2, 4), (1, 2)],
        forward: false,
        retyped: true,
    });
    let mut builder = ChangeSet::builder(10);
    builder.replace(0..0, "é");
    f.map(&builder.build());
    assert_eq!(f.others.undecided.as_ref().unwrap().order, vec![(2, 6), (1, 4)]);
    f.clamp(&Text::from("abcé"));
    assert_eq!(f.others.undecided.as_ref().unwrap().order, vec![(2, 5), (1, 3)]);
}
