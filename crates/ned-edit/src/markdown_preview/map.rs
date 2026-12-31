// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub source: Range<u32>,
    pub preview: Range<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockMap {
    blocks: Vec<Block>,
}

impl BlockMap {
    /// Blocks must be in document order for `preview_line`'s binary search.
    pub fn new(mut blocks: Vec<Block>) -> BlockMap {
        blocks.retain(|b| !b.source.is_empty() && !b.preview.is_empty());
        BlockMap { blocks }
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Map proportionally within a block. Gaps map to the next block's start.
    pub fn preview_line(&self, line: u32) -> u32 {
        let blocks = &self.blocks;
        let after = blocks.partition_point(|b| b.source.start <= line);
        let Some(block) = after.checked_sub(1).and_then(|i| blocks.get(i)) else {
            return blocks.first().map_or(0, |b| b.preview.start);
        };
        let (source, target) = (&block.source, &block.preview);
        if line >= source.end {
            return blocks
                .get(after)
                .map_or(target.end.saturating_sub(1), |next| next.preview.start);
        }
        let span = |r: &Range<u32>| u64::from(r.end - r.start);
        let into = u64::from(line - source.start) * span(target) / span(source).max(1);
        target.start + u32::try_from(into).unwrap_or(0)
    }
}
