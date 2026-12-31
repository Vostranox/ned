// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::Path;
use std::sync::Arc;

use ned_base::Merge;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GrepHit {
    pub path: Arc<Path>,
    /// Its 1-based line number.
    pub line_number: u64,
    /// No line ending. Empty when `max_columns` is exceeded.
    pub line: Vec<u8>,
    pub omitted: bool,
    /// Jump range in the original bytes when the line was omitted.
    pub omitted_match: Option<std::ops::Range<usize>>,
}

/// Hits in line order within each file. Batches from different files can interleave.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GrepBatch {
    pub hits: Vec<GrepHit>,
}

impl Merge for GrepBatch {
    fn merge(&mut self, later: Self) {
        self.hits.extend(later.hits);
    }

    fn weight(&self) -> usize {
        self.hits.len()
    }
}
