// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Unchanged rows are shared across snapshots. The UI uses [`DisplayRow::hash`] to detect damage.

use std::hash::{Hash, Hasher};
use std::ops::Range;

use ned_base::Pos;
pub use ned_text::{FringeBitmap, GraphCell, VcsKind};
use rustc_hash::FxHasher;

use crate::hit::HitTarget;
use crate::metrics::Advance;
use crate::style::{Rgba, StyleId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowKind {
    Text {
        /// The 0-based buffer line.
        line: u32,
        /// The wrapped row within the line.
        sub: u16,
    },
    Virtual {
        /// The anchor line.
        line: u32,
        /// Row within the anchor line's entire block, including the text rows.
        idx: u32,
        /// Row within this decoration, counting wrapped rows.
        decor_row: u32,
    },
    /// The placeholder of a fold over `first..=last`.
    Fold {
        first: u32,
        last: u32,
    },
    /// A filler row of an aligned diff.
    Filler {
        after_line: u32,
    },
    PastEnd,
    ModeLine,
    Header,
    Echo,
    Float,
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct RunFlags: u16 {
        /// Only ASCII, one byte per cell.
        const ASCII = 1;
        const WIDE = 1 << 1;
        const TAB = 1 << 2;
        const ESCAPE = 1 << 3;
        /// Includes text runs whose spaces draw as marks in [`Run::marks`].
        const WS_MARK = 1 << 4;
        const VIRTUAL = 1 << 5;
        const ELLIPSIS = 1 << 6;
        const CAP_LEFT = 1 << 7;
        const CAP_RIGHT = 1 << 8;
        /// A fake cursor drawn as a box over the run.
        const FAKE_BOX = 1 << 9;
        /// A fake cursor drawn as a bar before the run.
        const FAKE_BAR = 1 << 10;
        /// Draw glyphs at the variable-pitch advances used by layout.
        const PROSE = 1 << 11;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Run {
    /// Left edge in pixels from the text area's origin.
    pub x: u32,
    pub w: u32,
    pub cells: u16,
    /// The byte range of the run's text in [`DisplayRow::text`].
    pub text: (u32, u32),
    pub style: StyleId,
    /// Literal colours override the style, as for process output.
    pub fg: Option<Rgba>,
    pub bg: Option<Rgba>,
    pub flags: RunFlags,
    /// Draw spaces as `·` without a separate run per mark. [`StyleId::DEFAULT`] disables marks.
    pub marks: StyleId,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Gutter {
    pub text: Box<str>,
    pub style: StyleId,
    /// Styles over byte ranges of `text` in place of `style` (a label's keys); empty for a number.
    pub faces: Box<[(Range<u32>, StyleId)]>,
    pub left: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FringeMark {
    pub bitmap: FringeBitmap,
    pub style: StyleId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapStop {
    /// Left edge in pixels from the text area's origin.
    pub x: u32,
    pub w: u32,
    pub cells: u16,
    /// For buffer positions, equal byte and cell counts map each cell to its own byte.
    /// Otherwise all cells map to the same position, as for a cluster or tab.
    pub bytes: u16,
    pub target: HitTarget,
}

/// A row's column width. Keep the exact float bits and compute the reciprocal only for a hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowGrid(u32);

impl From<Advance> for RowGrid {
    fn from(grid: Advance) -> Self {
        Self(grid.px().to_bits())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowMap {
    /// Stops sorted by `x`, not overlapping.
    pub stops: Box<[MapStop]>,
    /// Past the last stop, hit EOL, the first truncated character or the last character of a continued row.
    pub end: Option<Pos>,
    /// Use snapped edges for linear stops on the grid. Off-grid stops split their width evenly.
    pub grid: Option<RowGrid>,
}

impl RowMap {
    /// Gaps map to the next stop. Empty rows and pixels past the final stop map to [`RowMap::end`].
    pub fn target_at(&self, x: u32) -> HitTarget {
        self.hit_at(x).0
    }

    /// Inline text and the character at its anchor have the same position.
    pub(crate) fn hit_at(&self, x: u32) -> (HitTarget, bool) {
        let i = self.stops.partition_point(|s| s.x <= x);
        let Some(stop) = i.checked_sub(1).map(|i| &self.stops[i]) else {
            return (
                self.stops.first().map_or_else(|| self.end_target(), |s| s.target),
                false,
            );
        };
        let dx = x - stop.x;
        if dx >= stop.w {
            return (
                self.stops
                    .get(i)
                    .map_or_else(|| self.end_target(), |next| next.target),
                false,
            );
        }
        let target = match stop.target {
            HitTarget::Pos(p) if stop.bytes == stop.cells => {
                HitTarget::Pos(p + self.cell_in(stop, dx) as usize)
            }
            // A virtual row is one stop: the cell under the pointer is its column.
            HitTarget::Virtual {
                decor,
                idx,
                anchor,
                col,
            } => HitTarget::Virtual {
                decor,
                idx,
                anchor,
                col: col.saturating_add(u16::try_from(self.cell_in(stop, dx)).unwrap_or(u16::MAX)),
            },
            target => target,
        };
        (target, stop.bytes == 0 && matches!(target, HitTarget::Pos(_)))
    }

    fn cell_in(&self, stop: &MapStop, dx: u32) -> u32 {
        if let Some(grid) = self.grid.and_then(|width| Advance::new(f32::from_bits(width.0))) {
            let first = grid.col_at(stop.x);
            if grid.span(first, u32::from(stop.cells)) == (stop.x, stop.w) {
                return grid.col_at(stop.x + dx) - first;
            }
        }
        // `dx < w`, so the cell lies below `cells` and the cast is lossless.
        (u64::from(dx) * u64::from(stop.cells) / u64::from(stop.w)) as u32
    }

    pub fn past_end(&self, x: u32) -> bool {
        self.stops.last().is_none_or(|s| x >= s.x.saturating_add(s.w))
    }

    pub(crate) fn end_target(&self) -> HitTarget {
        self.end.map_or(HitTarget::None, HitTarget::Pos)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayRow {
    /// Excludes the row's y position.
    pub hash: u64,
    pub kind: RowKind,
    pub height: u16,
    pub baseline: u16,
    /// Run and margin text includes escapes, but spaces drawn with [`Run::marks`] stay spaces.
    pub text: Box<str>,
    /// The runs, sorted by x.
    pub runs: Box<[Run]>,
    pub gutter: Option<Gutter>,
    /// Left and right fringe marks.
    pub fringe: [Option<FringeMark>; 2],
    pub margin: Option<Box<[Run]>>,
    /// A style filling from the last run to the text area's edge (`:extend`).
    pub extend: Option<StyleId>,
    /// Line band behind the fringes, margins and gutter.
    pub band: Option<StyleId>,
    /// Draw the row's ink at half opacity over its usual backgrounds.
    pub faded: bool,
    pub map: RowMap,
    /// Background under the text area and corner radius in pixels.
    pub shape: Option<(StyleId, u16)>,
    pub guides: Option<Box<[Guide]>>,
    /// Except for prose, layout reorders clusters and shifts runs, map and cursors together
    /// to leave one cell at the right edge when space permits.
    pub rtl: bool,
}

/// Shared by chips, pills and current rows. Regions, line bands and git bars stay square.
/// Scale with row height to give three logical pixels at the default size.
#[must_use]
pub const fn small_radius(row_height: u32) -> u16 {
    let r = row_height.saturating_mul(3).saturating_add(10) / 20;
    if r == 0 {
        1
    } else if r > u16::MAX as u32 {
        u16::MAX
    } else {
        r as u16
    }
}

impl RowMap {
    pub fn content_end(&self) -> u32 {
        self.stops.last().map_or(0, |s| s.x + s.w)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Guide {
    pub col: u16,
    /// Whether it is the innermost guide of the block holding point.
    pub active: bool,
    pub style: StyleId,
}

impl DisplayRow {
    pub fn new(kind: RowKind, height: u16, baseline: u16) -> Self {
        Self {
            hash: 0,
            kind,
            height,
            baseline,
            text: Box::from(""),
            runs: Box::new([]),
            gutter: None,
            fringe: [None, None],
            margin: None,
            extend: None,
            band: None,
            faded: false,
            shape: None,
            map: RowMap::default(),
            guides: None,
            rtl: false,
        }
    }

    /// The hash of everything drawn (the map is not drawn).
    pub fn compute_hash(&self) -> u64 {
        let mut h = FxHasher::default();
        (self.kind, self.height, self.baseline).hash(&mut h);
        self.text.hash(&mut h);
        self.runs.hash(&mut h);
        self.gutter.hash(&mut h);
        self.fringe.hash(&mut h);
        self.margin.hash(&mut h);
        self.extend.hash(&mut h);
        self.band.hash(&mut h);
        self.faded.hash(&mut h);
        self.shape.hash(&mut h);
        self.guides.hash(&mut h);
        self.rtl.hash(&mut h);
        h.finish()
    }

    /// The row with [`DisplayRow::hash`] filled in; builders call it last.
    #[must_use]
    pub fn sealed(mut self) -> Self {
        self.hash = self.compute_hash();
        self
    }

    pub fn run_text(&self, run: &Run) -> &str {
        let (start, end) = (run.text.0 as usize, run.text.1 as usize);
        self.text.get(start..end).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stop(x: u32, w: u32, cells: u16, bytes: u16, at: Pos) -> MapStop {
        MapStop {
            x,
            w,
            cells,
            bytes,
            target: HitTarget::Pos(at),
        }
    }

    #[test]
    fn maps_resolve_linear_stops_and_clusters() {
        // "ab本c" in 8 px cells, then "de" in 10 px cells.
        let map = RowMap {
            stops: Box::new([
                stop(0, 16, 2, 2, 10),
                stop(16, 16, 2, 3, 12),
                stop(32, 8, 1, 1, 15),
                stop(40, 20, 2, 2, 16),
            ]),
            end: Some(18),
            grid: None,
        };
        let gap = RowMap {
            stops: Box::new([stop(0, 8, 1, 1, 0), stop(24, 8, 1, 1, 5)]),
            ..RowMap::default()
        };
        let empty = RowMap {
            end: Some(42),
            ..RowMap::default()
        };
        for (row, x, want) in [
            (&map, 0, HitTarget::Pos(10)),
            (&map, 9, HitTarget::Pos(11)),
            (&map, 17, HitTarget::Pos(12)),
            (&map, 31, HitTarget::Pos(12)),
            (&map, 33, HitTarget::Pos(15)),
            (&map, 49, HitTarget::Pos(16)),
            (&map, 50, HitTarget::Pos(17)),
            (&map, 59, HitTarget::Pos(17)),
            (&map, 60, HitTarget::Pos(18)),
            (&map, 200, HitTarget::Pos(18)),
            (&gap, 12, HitTarget::Pos(5)),
            (&gap, 40, HitTarget::None),
            (&empty, 0, HitTarget::Pos(42)),
            (&empty, 500, HitTarget::Pos(42)),
            (&RowMap::default(), 3, HitTarget::None),
        ] {
            assert_eq!(row.target_at(x), want, "x = {x}");
        }
    }

    #[test]
    fn inline_text_and_its_anchor_have_distinct_hits() {
        let map = RowMap {
            stops: Box::new([stop(0, 16, 2, 0, 20), stop(16, 24, 3, 3, 20)]),
            ..RowMap::default()
        };
        assert_eq!(map.hit_at(15), (HitTarget::Pos(20), true));
        assert_eq!(map.hit_at(16), (HitTarget::Pos(20), false));
    }

    #[test]
    fn linear_stops_on_the_true_advance_hit_between_snapped_edges() {
        // Ten ASCII cells of 8.4 px from column 3: edges at 25, 34, 42, 50, 59, 67, 76, 84, 92, 101, 109.
        let grid = Advance::new(8.4).expect("positive");
        let (x, w) = grid.span(3, 10);
        let map = RowMap {
            stops: Box::new([stop(x, w, 10, 10, 100)]),
            end: Some(110),
            grid: Some(grid.into()),
        };
        for cell in 0..10 {
            let (left, width) = grid.span(3 + cell, 1);
            let at = |px| map.target_at(px);
            let want = HitTarget::Pos(100 + cell as usize);
            assert_eq!(
                (at(left), at(left + width - 1)),
                (want, want),
                "cell {cell} at {left}"
            );
        }
        assert_eq!(
            map.target_at(109),
            HitTarget::Pos(110),
            "right of the stop is the end"
        );
        let shifted = RowMap {
            stops: Box::new([stop(x + 1, w, 10, 10, 100)]),
            ..map
        };
        assert_eq!(
            shifted.target_at(x + 1 + w - 1),
            HitTarget::Pos(109),
            "off the grid: even shares"
        );
    }
}
