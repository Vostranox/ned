// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Streaming candidate matching and history-based ranking.

pub mod arena;
pub mod coordinator;
pub mod frecency;
mod matchers;
pub mod pattern;
mod refine;
pub mod snapshot;

pub use arena::{ItemBatch, ItemKind, name_start};
pub use coordinator::{
    Coordinator, InputEnd, ItemSink, MatchError, MatchPool, MatchReady, PushError, SnapshotReader,
};
pub use frecency::{FrecencyRanks, PostRules, SortKey};
pub use pattern::{
    Case, Component, Dialect, Highlight, ItemMatcher, PathMatch, Pattern, PatternConfig, Query, Style,
    Translation,
};
pub use snapshot::{MatchSnapshot, Row};

use arena::Chunk;
use matchers::{Step, match_chunk};

/// Indices follow input order. Check annotations with [`Pattern::matches_annotation`].
pub fn filter<'a>(pattern: &Pattern, items: impl IntoIterator<Item = &'a str>) -> Vec<u32> {
    let steps: Vec<&Step> = pattern.steps().iter().collect();
    Chunk::build(items)
        .iter()
        .flat_map(|chunk| {
            match_chunk(chunk, &steps, None)
                .into_iter()
                .map(|i| chunk.id(i as usize))
        })
        .collect()
}
