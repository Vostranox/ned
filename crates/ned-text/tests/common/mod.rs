// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(dead_code, reason = "each test target uses a part of the helpers")]

use ned_text::ChangeSet;
use proptest::prelude::*;

const ALPHABET: &[char] = &['a', 'b', 'c', ' ', '\n', '\r', '\t', 'é', '日', '👍'];

pub fn text() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(ALPHABET), 0..40).prop_map(|cs| cs.into_iter().collect())
}

/// Seeds of edits: a start and a length in characters, and the inserted text.
pub fn edit_seeds() -> impl Strategy<Value = Vec<(usize, usize, String)>> {
    prop::collection::vec((0..50usize, 0..6usize, inserted()), 0..5)
}

fn inserted() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(ALPHABET), 0..4).prop_map(|cs| cs.into_iter().collect())
}

pub fn change(text: &str, seeds: &[(usize, usize, String)]) -> ChangeSet {
    let boundaries: Vec<usize> = text.char_indices().map(|(i, _)| i).chain([text.len()]).collect();
    let mut spans: Vec<(usize, usize, &str)> = seeds
        .iter()
        .map(|(start, len, s)| {
            let first = start % boundaries.len();
            let last = (first + len).min(boundaries.len() - 1);
            (boundaries[first], boundaries[last], s.as_str())
        })
        .collect();
    spans.sort_by_key(|(start, _, _)| *start);
    let mut builder = ChangeSet::builder(text.len());
    let mut end = 0;
    for (start, stop, s) in spans {
        let start = start.max(end);
        let stop = stop.max(start);
        builder.replace(start..stop, s);
        end = stop;
    }
    builder.build()
}
