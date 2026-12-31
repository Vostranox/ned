// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core resolves faces into a style table that is append-only within an epoch.

pub use ned_text::Rgba;

use crate::IconShape;

/// An index into the [`StyleTable`] of the snapshot. Style 0 is the frame's default face.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StyleId(pub u32);

impl StyleId {
    pub const DEFAULT: StyleId = StyleId(0);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnderlineKind {
    Line,
    Wave,
    Double,
    Dotted,
    Dashed,
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct StyleFlags: u16 {
        const INVERSE = 1;
        const HATCH = 1 << 1;
        const GRAPH = 1 << 2;
        /// Draw a separate block over each cell of the pill.
        const BLOCK = 1 << 3;
        /// Position glyphs using [`crate::metrics::ProseMetrics`] advances.
        const PROSE = 1 << 4;
    }
}

/// Graph marks overlay the preceding cell in their own face. This one extends a node
/// down to the next row.
pub const GRAPH_STEM: char = '\u{329}';

/// Continue straight through a branch cell.
pub const GRAPH_DOWN: char = '\u{20d2}';

/// Turn from the stem above into the branch's row.
pub const GRAPH_TURN: char = '\u{322}';

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Style {
    pub fg: Rgba,
    pub bg: Option<Rgba>,
    /// Font weights use 400 for regular and 700 for bold.
    pub weight: u16,
    pub italic: bool,
    pub size_pct: u16,
    pub underline: Option<(UnderlineKind, Rgba)>,
    pub overline: Option<Rgba>,
    pub strike: Option<Rgba>,
    /// Box colour and width in pixels. Only boxes with their own background get rounded corners.
    pub boxed: Option<(Rgba, u8)>,
    pub pill: Option<Rgba>,
    pub flags: StyleFlags,
    /// Frontends without sprites draw the run's fallback text.
    pub icon: Option<IconShape>,
}

impl Style {
    pub const fn plain(fg: Rgba) -> Self {
        Self {
            fg,
            bg: None,
            weight: 400,
            italic: false,
            size_pct: 100,
            underline: None,
            overline: None,
            strike: None,
            boxed: None,
            pill: None,
            flags: StyleFlags::empty(),
            icon: None,
        }
    }
}

pub const PILL_GAP: u8 = 20;

static FALLBACK: Style = Style::plain(Rgba::rgb(0xff, 0xff, 0xff));

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleTable {
    /// Bumped by theme switches and face changes; styles of one epoch never change.
    pub epoch: u64,
    pub styles: Box<[Style]>,
    /// Percent of row height, split evenly above and below each pill.
    pub pill_gap: u8,
}

impl StyleTable {
    pub fn new(epoch: u64, default: Style, others: impl IntoIterator<Item = Style>) -> Self {
        Self {
            epoch,
            styles: std::iter::once(default).chain(others).collect(),
            pill_gap: PILL_GAP,
        }
    }

    /// The style `id`, or the default face for an id outside the table (a row built for a newer epoch).
    pub fn get(&self, id: StyleId) -> &Style {
        usize::try_from(id.0)
            .ok()
            .and_then(|i| self.styles.get(i))
            .unwrap_or_else(|| self.default_style())
    }

    pub fn default_style(&self) -> &Style {
        self.styles.first().unwrap_or(&FALLBACK)
    }
}

impl Default for StyleTable {
    fn default() -> Self {
        Self::new(0, FALLBACK, [])
    }
}
