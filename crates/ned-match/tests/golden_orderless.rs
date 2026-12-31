// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare matching candidate ids with the Orderless oracle in `tests/data/oracles/orderless/`.
//! Only known regexp and character-folding differences use `rust.out` without a dialect.
//! The Emacs dialect must match `emacs.out` throughout.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::unbounded;
use ned_base::CpuBudget;
use ned_match::{
    Case, Coordinator, Dialect, InputEnd, ItemBatch, ItemMatcher, MatchPool, Pattern, PatternConfig,
    PostRules, Translation, filter,
};
use ned_search::regex::{self as search, CaseMode, Context, Syntax};

const DIFFERENCES: [(&str, &str); 9] = [
    (
        "b{2}",
        "`{2}` repeats in ned's syntax; Emacs reads braces literally",
    ),
    (
        "a|b",
        "a bare pipe alternates in ned's syntax; it is literal in Emacs",
    ),
    (
        r"\(foo\)",
        "escaped parentheses are literal in ned's syntax and a group in Emacs",
    ),
    (
        r"o\{2\}",
        "escaped braces are literal in ned's syntax and an interval in Emacs",
    ),
    (
        r"\'",
        r"`\'` is a quote in ned's syntax and the end of the text in Emacs",
    ),
    (
        "$$",
        "a `$` before the end anchor is an anchor in ned's syntax and a literal in Emacs",
    ),
    (
        r"\<lib",
        "ned's word start counts `_` as a word character, Emacs' does not",
    ),
    (r"\w+_", r"ned's `\w` holds `_`, Emacs' does not"),
    ("%cafe", "without a dialect, `%cafe` matches literal `cafe`"),
];

fn oracle(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data/oracles/orderless")
        .join(name);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn lines(name: &str) -> Vec<String> {
    oracle(name).lines().map(str::to_owned).collect()
}

fn candidates() -> Vec<String> {
    lines("cands.txt")
}

/// Tab-separated fields hold the query, count and comma-separated zero-based ids.
fn answers(name: &str) -> Vec<(String, Vec<u32>)> {
    oracle(name)
        .lines()
        .map(|line| {
            let mut fields = line.splitn(3, '\t');
            let query = fields.next().expect("a query").to_owned();
            let count: usize = fields.next().expect("a count").parse().expect("a number");
            let ids: Vec<u32> = fields
                .next()
                .unwrap_or("")
                .split(',')
                .filter(|id| !id.is_empty())
                .map(|id| id.parse().expect("an id"))
                .collect();
            assert_eq!(ids.len(), count, "{name}: the count of {query:?}");
            (query, ids)
        })
        .collect()
}

fn expected() -> Vec<(String, Vec<u32>)> {
    let emacs = answers("emacs.out");
    let prototype: BTreeMap<String, Vec<u32>> = answers("rust.out").into_iter().collect();
    assert_eq!(emacs.len(), 73);
    emacs
        .into_iter()
        .map(|(query, ids)| {
            if DIFFERENCES.iter().any(|(q, _)| *q == query) {
                let theirs = prototype[&query].clone();
                assert_ne!(theirs, ids, "{query:?} is listed as a difference");
                (query, theirs)
            } else {
                (query, ids)
            }
        })
        .collect()
}

fn check(name: &str, expected: &[(String, Vec<u32>)], mut answer: impl FnMut(&str) -> Vec<u32>) {
    let wrong: Vec<String> = expected
        .iter()
        .filter_map(|(query, ids)| {
            let mut got = answer(query);
            got.sort_unstable();
            (got != *ids).then(|| {
                let at = ids.iter().zip(&got).take_while(|(a, b)| a == b).count();
                let id = |list: &[u32]| list.get(at).map_or_else(|| "end".to_owned(), u32::to_string);
                format!(
                    "{query:?}: {} expected, {} matched, at index {at} expected id {}, got {}",
                    ids.len(),
                    got.len(),
                    id(ids),
                    id(&got)
                )
            })
        })
        .collect();
    assert!(
        wrong.is_empty(),
        "{name}: {} of {} queries differ:\n{}",
        wrong.len(),
        expected.len(),
        wrong.join("\n")
    );
}

/// Sort ids before comparison because the coordinator returns rows in bucket order.
fn through_a_coordinator(name: &str, candidates: &[String], expected: &[(String, Vec<u32>)], batch: usize) {
    let pool = Arc::new(MatchPool::new(CpuBudget::new(2)).expect("the pool starts"));
    let (ready, published) = unbounded();
    let coordinator = Coordinator::spawn(pool, PatternConfig::default(), move |r| {
        let _ = ready.send(r);
    })
    .expect("the coordinator starts");
    let sink = coordinator.sink();
    for (k, slice) in candidates.chunks(batch).enumerate() {
        let mut batch = ItemBatch::in_bucket(u32::try_from(k % 3).expect("small"));
        batch.extend(slice);
        let ids = sink.push(batch).expect("the coordinator runs");
        assert_eq!(ids.len(), slice.len());
    }
    coordinator.end_input(InputEnd::Keep);
    check(name, expected, |query| {
        let epoch = coordinator.set_query(query, PostRules::none());
        loop {
            let r = published
                .recv_timeout(Duration::from_secs(20))
                .expect("a snapshot is published");
            if r.epoch == epoch && r.complete {
                break;
            }
        }
        let snapshot = coordinator.snapshot();
        assert_eq!(snapshot.items(), candidates.len());
        snapshot.rows(0..snapshot.len()).map(|row| row.id).collect()
    });
    coordinator.stop();
}

#[test]
fn filter_single_items_and_streaming_agree_with_the_oracles() {
    let case = answers("case.out");
    assert_eq!(case.len(), 52);
    let config = PatternConfig::default();
    for (name, candidates, expected, batch) in [
        ("orderless", candidates(), expected(), 400),
        ("case", lines("case-cands.txt"), case, 7),
    ] {
        check(&format!("{name} filter"), &expected, |query| {
            filter(
                &Pattern::compile(query, &config),
                candidates.iter().map(String::as_str),
            )
        });
        check(&format!("{name} is_match"), &expected, |query| {
            let pattern = Pattern::compile(query, &config);
            (0u32..)
                .zip(&candidates)
                .filter(|(_, item)| pattern.is_match(item))
                .map(|(id, _)| id)
                .collect()
        });
        through_a_coordinator(&format!("{name} coordinator"), &candidates, &expected, batch);
    }
}

#[test]
fn single_item_checks_read_line_feeds_like_the_store() {
    let items: Vec<String> = candidates()
        .iter()
        .take(600)
        .map(|item| {
            let middle = item
                .char_indices()
                .nth(item.chars().count() / 2)
                .map_or(0, |(at, _)| at);
            format!("{}\n{}", &item[..middle], &item[middle..])
        })
        .collect();
    let config = PatternConfig::default();
    for (query, _) in expected() {
        let pattern = Pattern::compile(&query, &config);
        let single: Vec<u32> = (0u32..)
            .zip(&items)
            .filter(|(_, item)| pattern.is_match(item))
            .map(|(id, _)| id)
            .collect();
        let stored = filter(&pattern, items.iter().map(String::as_str));
        assert_eq!(single, stored, "{query:?}");
    }
}

/// Keep this dialect in sync with the picker in `ned-complete`.
struct Emacs;

impl Dialect for Emacs {
    fn regexp(&self, pattern: &str, case: Case) -> Option<Translation> {
        let translated = search::emacs::translate(pattern, true).ok()?;
        if !translated.needs_fancy {
            return Some(Translation::Regex(translated.pattern));
        }
        let case = match case {
            Case::Fold => CaseMode::Fold,
            Case::Exact => CaseMode::Exact,
        };
        let pattern = search::Pattern::compile(pattern, Syntax::Emacs, case, Context::Picker).ok()?;
        Some(Translation::Item(Arc::new(Backtracking(pattern.matcher().ok()?))))
    }

    fn char_fold(&self, text: &str, _case: Case) -> Option<Translation> {
        Some(Translation::Regex(search::charfold::to_regex(text, false)))
    }
}

struct Backtracking(search::Matcher);

impl ItemMatcher for Backtracking {
    fn is_match(&self, item: &str) -> bool {
        // An engine that gives up on an item finds no match in it.
        self.0.is_match(item.as_bytes()).unwrap_or(false)
    }

    fn spans(&self, item: &str, out: &mut Vec<Range<usize>>) -> bool {
        match self.0.find_at(item.as_bytes(), 0) {
            Ok(Some(span)) => {
                out.push(span);
                true
            }
            Ok(None) | Err(_) => false,
        }
    }
}

#[test]
fn with_ned_searchs_emacs_dialect_every_answer_is_emacs() {
    let candidates = candidates();
    let config = PatternConfig {
        dialect: Some(Arc::new(Emacs)),
        ..PatternConfig::default()
    };
    let emacs = answers("emacs.out");
    assert_eq!(emacs.len(), 73);
    check("emacs dialect", &emacs, |query| {
        filter(
            &Pattern::compile(query, &config),
            candidates.iter().map(String::as_str),
        )
    });
}

#[test]
fn the_translators_word_class_is_the_minibuffers() {
    let nonword: Vec<(u32, u32)> = lines("nonword.txt")
        .iter()
        .map(|line| {
            let (low, high) = line.split_once(' ').expect("a range");
            let hex = |text: &str| u32::from_str_radix(text, 16).expect("hex");
            (hex(low), hex(high))
        })
        .collect();
    let emacs = |c: char| {
        if c.is_ascii() {
            return c.is_ascii_alphanumeric() || matches!(c, '$' | '%');
        }
        let code = u32::from(c);
        let after = nonword.partition_point(|&(_, high)| high < code);
        nonword.get(after).is_none_or(|&(low, _)| code < low)
    };
    let word = search::Pattern::compile(r"\`\w\'", Syntax::Emacs, CaseMode::Exact, Context::Picker)
        .and_then(|pattern| pattern.matcher())
        .expect("a word matcher");
    let mut utf8 = [0; 4];
    let differ: Vec<String> = (0..=u32::from(char::MAX))
        .filter_map(char::from_u32)
        .filter(|&c| {
            emacs(c)
                != word
                    .is_match(c.encode_utf8(&mut utf8).as_bytes())
                    .expect("a match")
        })
        .map(|c| format!("U+{:04X}", u32::from(c)))
        .collect();
    assert!(
        differ.is_empty(),
        "{} characters differ: {}",
        differ.len(),
        differ.iter().take(40).cloned().collect::<Vec<_>>().join(" ")
    );
}
