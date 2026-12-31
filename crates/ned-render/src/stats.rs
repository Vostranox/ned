// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::time::Duration;

/// The cost of one [`Renderer::prepare`](crate::Renderer::prepare).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameStats {
    /// Row slots in the frame, including float frames and dividers.
    pub rows: u32,
    pub rebuilt: u32,
    /// Includes layer rebuilds during a retry, even if slot shapes stayed the same.
    pub relaid: bool,
    /// Includes clears at old locations.
    pub upload_bytes: u64,
    pub rasterized: u32,
    /// At most one per frame. Further failures count as dropped glyphs.
    pub atlas_resets: u32,
    /// Glyphs and sprites that did not fit the atlas.
    pub dropped: u32,
    /// Time spent in [`Renderer::prepare_with`](crate::Renderer::prepare_with), after terminal extraction.
    pub prepare: Duration,
}
