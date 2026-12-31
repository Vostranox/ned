// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Pickers rank candidates once before filtering. [`PostRules`] can promote exact matches
//! and defaults after filtering.
//! The history length, decay and cutoff follow `prescient.el`.

use std::cmp::Reverse;
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::arena::Chunk;
use crate::pattern::Pattern;
use crate::snapshot::{Hit, Survivors};

pub const HISTORY_LENGTH: usize = 100;

pub const FREQUENCY_DECAY: f64 = 0.997;

pub const FREQUENCY_THRESHOLD: f64 = 0.05;

#[derive(Clone, Debug, Default)]
pub struct FrecencyRanks {
    /// The most recent first.
    history: Vec<String>,
    frequency: FxHashMap<String, f64>,
    positions: FxHashMap<String, usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SortKey {
    position: usize,
    frequency: Reverse<u64>,
    length: usize,
}

impl FrecencyRanks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn restore(
        history: impl IntoIterator<Item = String>,
        frequencies: impl IntoIterator<Item = (String, f64)>,
    ) -> Self {
        let mut prescient = Self::new();
        for candidate in history {
            if prescient.history.len() < HISTORY_LENGTH && !prescient.positions.contains_key(&candidate) {
                prescient
                    .positions
                    .insert(candidate.clone(), prescient.history.len());
                prescient.history.push(candidate);
            }
        }
        prescient.frequency = frequencies
            .into_iter()
            .filter(|(_, frequency)| *frequency >= FREQUENCY_THRESHOLD)
            .collect();
        prescient
    }

    /// Increment the pick before decaying all frequencies, including its own.
    pub fn remember(&mut self, candidate: &str) {
        if let Some(at) = self.positions.get(candidate).copied() {
            let picked = self.history.remove(at);
            self.history.insert(0, picked);
        } else {
            self.history.insert(0, candidate.to_owned());
            if self.history.len() > HISTORY_LENGTH
                && let Some(dropped) = self.history.pop()
            {
                self.positions.remove(&dropped);
            }
        }
        for (at, candidate) in self.history.iter().enumerate() {
            if let Some(position) = self.positions.get_mut(candidate) {
                *position = at;
            } else {
                self.positions.insert(candidate.clone(), at);
            }
        }
        *self.frequency.entry(candidate.to_owned()).or_insert(0.0) += 1.0;
        self.frequency.retain(|_, frequency| {
            *frequency *= FREQUENCY_DECAY;
            *frequency >= FREQUENCY_THRESHOLD
        });
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    pub fn frequencies(&self) -> impl Iterator<Item = (&str, f64)> + '_ {
        self.frequency
            .iter()
            .map(|(candidate, f)| (candidate.as_str(), *f))
    }

    /// The history position of `candidate`, [`HISTORY_LENGTH`] when it has none.
    pub fn position(&self, candidate: &str) -> usize {
        self.positions.get(candidate).copied().unwrap_or(HISTORY_LENGTH)
    }

    pub fn frequency(&self, candidate: &str) -> f64 {
        self.frequency.get(candidate).copied().unwrap_or(0.0)
    }

    /// Only candidates without a recorded frequency use character count to break ties.
    pub fn key(&self, candidate: &str) -> SortKey {
        let frequency = self.frequency.get(candidate).copied();
        SortKey {
            position: self.position(candidate),
            frequency: Reverse(frequency.map_or(0, f64::to_bits)),
            length: match frequency {
                Some(_) => 0,
                None => candidate.chars().count(),
            },
        }
    }

    /// Candidate indices in stable rank order.
    /// Most candidates in large tables are new. The bit filter skips most hash lookups.
    pub fn presort<S: AsRef<str>>(&self, candidates: &[S]) -> Vec<u32> {
        let known = Known::new(self.history.iter().chain(self.frequency.keys()));
        let mut keyed: Vec<(SortKey, u32)> = Vec::new();
        let mut lengths: Vec<u32> = Vec::with_capacity(candidates.len());
        for (candidate, k) in candidates.iter().zip(0u32..) {
            let candidate = candidate.as_ref();
            if known.contains(candidate) {
                keyed.push((self.key(candidate), k));
                lengths.push(KNOWN);
            } else {
                let length = if candidate.is_ascii() {
                    candidate.len()
                } else {
                    candidate.chars().count()
                };
                lengths.push(u32::try_from(length).map_or(KNOWN - 1, |l| l.min(KNOWN - 1)));
            }
        }
        keyed.sort_unstable();
        let mut order: Vec<u32> = keyed.into_iter().map(|(_, k)| k).collect();
        order.extend(by_length(&lengths));
        order
    }
}

struct Known<'a> {
    bits: Vec<u64>,
    strings: FxHashSet<&'a str>,
}

impl<'a> Known<'a> {
    const BITS: usize = 1 << 16;

    fn new(strings: impl Iterator<Item = &'a String>) -> Self {
        let mut known = Self {
            bits: vec![0; Self::BITS / 64],
            strings: FxHashSet::default(),
        };
        for string in strings {
            let slot = Self::slot(string);
            known.bits[slot / 64] |= 1 << (slot % 64);
            known.strings.insert(string);
        }
        known
    }

    fn contains(&self, candidate: &str) -> bool {
        let slot = Self::slot(candidate);
        self.bits[slot / 64] & (1 << (slot % 64)) != 0 && self.strings.contains(candidate)
    }

    fn slot(s: &str) -> usize {
        let bytes = s.as_bytes();
        let mut tail = [0u8; 8];
        let last = &bytes[bytes.len().saturating_sub(8)..];
        tail[..last.len()].copy_from_slice(last);
        let mixed = (u64::from_le_bytes(tail) ^ bytes.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (mixed >> 48) as usize
    }
}

/// The length entry of a known candidate in [`FrecencyRanks::presort`].
const KNOWN: u32 = u32::MAX;

fn by_length(lengths: &[u32]) -> Vec<u32> {
    let mut starts = vec![0usize; COUNTED + 1];
    let mut long: Vec<(u32, u32)> = Vec::new();
    for (&length, k) in lengths.iter().zip(0u32..) {
        match usize::try_from(length) {
            Ok(short) if short < COUNTED => starts[short + 1] += 1,
            _ if length == KNOWN => {}
            _ => long.push((length, k)),
        }
    }
    for at in 1..starts.len() {
        starts[at] += starts[at - 1];
    }
    let mut order = vec![0u32; starts[COUNTED]];
    for (&length, k) in lengths.iter().zip(0u32..) {
        if let Ok(short) = usize::try_from(length)
            && short < COUNTED
        {
            order[starts[short]] = k;
            starts[short] += 1;
        }
    }
    long.sort_unstable();
    order.extend(long.into_iter().map(|(_, k)| k));
    order
}

const COUNTED: usize = 1024;

/// The snapshot promotes the first hit for each rule. By default it hides the other hits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostRules {
    front: Vec<Box<str>>,
    delimiter: Option<char>,
    pub(crate) keep_duplicates: bool,
}

impl PostRules {
    pub fn none() -> Self {
        Self::default()
    }

    /// `field` is the input after the completion boundary.
    pub fn input_first(field: &str, file_prompt: bool, default: Option<&str>) -> Self {
        let mut front = Vec::new();
        if !field.is_empty() {
            front.push(field.to_owned());
            if file_prompt && !field.ends_with('/') {
                front.push(format!("{field}/"));
            }
        }
        if let Some(default) = default.filter(|d| !d.is_empty()) {
            front.push(default.to_owned());
        }
        Self::front(front)
    }

    /// These strings first, in this order (duplicates count once).
    pub fn front<S: Into<String>>(strings: impl IntoIterator<Item = S>) -> Self {
        let mut front: Vec<Box<str>> = Vec::new();
        for string in strings {
            let string: Box<str> = string.into().into_boxed_str();
            if !front.contains(&string) {
                front.push(string);
            }
        }
        Self {
            front,
            ..Self::default()
        }
    }

    /// Equal labels can refer to different destinations.
    #[must_use]
    pub fn keep_duplicates(mut self, keep: bool) -> Self {
        self.keep_duplicates = keep;
        self
    }

    /// Compare the part before the description when a candidate submits only its first field.
    #[must_use]
    pub fn before(mut self, delimiter: Option<char>) -> Self {
        self.delimiter = delimiter;
        self
    }

    pub fn len(&self) -> usize {
        self.front.len()
    }

    pub fn is_empty(&self) -> bool {
        self.front.is_empty()
    }

    /// For plain rows, skip values the query cannot have matched. A searchable prefix,
    /// directory or description can make the full row match even when the value alone fails.
    pub(crate) fn active(&self, pattern: &Pattern) -> ActiveRules<'_> {
        ActiveRules {
            all: self,
            rules: self
                .front
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.contains('\n') && pattern.is_match(s))
                .map(|(rule, s)| (rule, &**s))
                .collect(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ActiveRules<'a> {
    rules: Vec<(usize, &'a str)>,
    all: &'a PostRules,
}

impl ActiveRules<'_> {
    /// Survivors whose values match a rule, in ascending order of survivor position.
    pub(crate) fn hits(&self, chunk: &Chunk, survivors: &Survivors) -> Arc<[Hit]> {
        let mut hits = Vec::new();
        if self.all.is_empty() {
            return Arc::from([]);
        }
        if let Some(delimiter) = self.all.delimiter {
            for at in 0..survivors.len() {
                let i = survivors.get(at);
                // An item stored altered is not the value it looks like.
                if chunk.altered(i) {
                    continue;
                }
                let text = chunk.own(i);
                let value = text.split_once(delimiter).map_or(text, |(value, _)| value);
                if let Some(rule) = self.all.front.iter().position(|s| &**s == value) {
                    hits.push(Hit { rule, at });
                }
            }
        } else if chunk.has_paths() {
            for at in 0..survivors.len() {
                let i = survivors.get(at);
                let length = chunk.own_len(i);
                if chunk.altered(i) {
                    continue;
                }
                if let Some(rule) = self
                    .all
                    .front
                    .iter()
                    .position(|s| s.len() == length && chunk.own(i) == &**s)
                {
                    hits.push(Hit { rule, at });
                }
            }
        } else if !self.rules.is_empty() {
            for at in 0..survivors.len() {
                let i = survivors.get(at);
                let length = chunk.item_len(i);
                if chunk.altered(i) {
                    continue;
                }
                if let Some(&(rule, _)) = self
                    .rules
                    .iter()
                    .find(|(_, s)| s.len() == length && chunk.item(i) == *s)
                {
                    hits.push(Hit { rule, at });
                }
            }
        }
        hits.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presort_agrees_with_a_stable_sort_by_key() {
        let mut prescient = FrecencyRanks::new();
        let words = ["lib", "src", "a", "bb", "lib/x", "é", "src/main.rs", "Cargo.toml"];
        for (k, word) in words.iter().enumerate() {
            for _ in 0..k % 3 + 1 {
                prescient.remember(word);
            }
        }
        let restored = FrecencyRanks::restore(
            prescient.history().iter().cloned(),
            [("bb".to_owned(), 1.0), ("zz".to_owned(), 1.0)],
        );
        let long = "x".repeat(COUNTED + 7);
        let mut candidates: Vec<String> = (0..500)
            .map(|k| format!("{}{}", words[k % words.len()], "y".repeat(k % 5)))
            .collect();
        candidates.extend(words.iter().map(|w| (*w).to_owned()));
        candidates.extend(["zz".to_owned(), long.clone(), "x".repeat(COUNTED + 2), long]);
        for prescient in [&prescient, &restored] {
            let mut expected: Vec<u32> = (0..u32::try_from(candidates.len()).unwrap()).collect();
            expected.sort_by_key(|&k| prescient.key(&candidates[k as usize]));
            assert_eq!(prescient.presort(&candidates), expected);
        }
    }

    #[test]
    fn active_rules_judge_an_item_of_paths_by_its_own_text() {
        use crate::arena::{ItemBatch, ItemKind, Store};
        let rules = PostRules::input_first("src", true, Some("lib.rs"));
        let active = rules.active(&Pattern::compile("src", &Default::default()));
        let mut batch = ItemBatch::new();
        // The first two items share searchable text, but only the first displays `src`.
        batch.push_as("src", ItemKind::InDir("~/a/"));
        batch.push_as("~/a/src", ItemKind::Path);
        batch.push_as("src/", ItemKind::Path);
        batch.push("src");
        batch.push_as("srcx", ItemKind::InDir("~/b/"));
        let mut store = Store::default();
        store.add(0, batch);
        store.seal();
        let chunk = &store.chunks()[0];
        assert!(chunk.has_paths());
        let survivors = Survivors::List(Arc::from([0, 1, 2, 3, 4]));
        assert_eq!(
            *active.hits(chunk, &survivors),
            [
                Hit { rule: 0, at: 0 },
                Hit { rule: 1, at: 2 },
                Hit { rule: 0, at: 3 }
            ]
        );
    }
}
