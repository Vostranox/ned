// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Time stamps are seconds since the Unix epoch.

pub mod acp_trust;
pub mod bookmarks;
pub mod frecency;
pub mod history;
pub mod menus;
pub mod places;
pub mod projects;
pub mod recent;
pub mod session;
pub mod startup;
pub mod trust;

use std::collections::BTreeMap;

/// Keep removals long enough for other instances to drop stale entries on merge.
pub const REMOVAL_KEPT: u64 = 30 * 24 * 60 * 60;

/// Removals win ties. Preserve local order, then append new entries in key order.
pub(crate) fn merge_keyed<T, K: Ord>(
    mine: Vec<T>,
    theirs: Vec<T>,
    removed: &BTreeMap<K, u64>,
    key: impl Fn(&T) -> K,
    time: impl Fn(&T) -> u64,
    newer: impl Fn(&T, &T) -> bool,
) -> Vec<T> {
    let mut theirs_by_key: BTreeMap<K, T> = BTreeMap::new();
    for entry in theirs {
        newer_in(&mut theirs_by_key, key(&entry), entry, &newer);
    }
    let mut at: BTreeMap<K, usize> = BTreeMap::new();
    let mut merged: Vec<T> = Vec::new();
    for entry in mine {
        let name = key(&entry);
        let winner = match theirs_by_key.remove(&name) {
            Some(other) if newer(&other, &entry) => other,
            _ => entry,
        };
        match at.get(&name) {
            Some(&i) if newer(&winner, &merged[i]) => merged[i] = winner,
            Some(_) => {}
            None => {
                at.insert(name, merged.len());
                merged.push(winner);
            }
        }
    }
    merged.extend(theirs_by_key.into_values());
    merged.retain(|entry| removed.get(&key(entry)).is_none_or(|at| *at < time(entry)));
    merged
}

fn newer_in<T, K: Ord>(by_key: &mut BTreeMap<K, T>, key: K, entry: T, newer: impl Fn(&T, &T) -> bool) {
    if by_key.get(&key).is_none_or(|kept| newer(&entry, kept)) {
        by_key.insert(key, entry);
    }
}

pub(crate) fn merge_removals(
    mine: BTreeMap<String, u64>,
    theirs: BTreeMap<String, u64>,
    now: u64,
) -> BTreeMap<String, u64> {
    let mut all = mine;
    for (key, at) in theirs {
        let kept = all.entry(key).or_insert(at);
        *kept = (*kept).max(at);
    }
    all.retain(|_, at| now.saturating_sub(*at) <= REMOVAL_KEPT);
    all
}
