// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The UI measures fonts for the core. Round `column × advance` at each edge so cells
//! meet on whole pixels without accumulating spacing errors.

use std::sync::Arc;

use smallvec::SmallVec;

pub use ned_text::ProseStyle;

/// The size classes a table can hold: every tenth from 50 to 500 % (the text scale's steps).
pub const MAX_SIZE_CLASSES: usize = 46;

pub type SizeClasses = SmallVec<[SizeMetrics; MAX_SIZE_CLASSES]>;

pub const SIZE_CLASS_RANGE: (u16, u16) = (50, 500);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SizeMetrics {
    pub pct: u16,
    /// The advance of one cell in pixels, rounded.
    pub advance: u16,
    /// The font's advance at the class's size, unrounded. `None` for whole cells of `advance`.
    pub true_advance: Option<Advance>,
    pub ascent: u16,
    pub descent: u16,
    /// The row height in pixels (at least the default cell height).
    pub row_h: u16,
}

impl SizeMetrics {
    pub fn grid(&self) -> Advance {
        self.true_advance.unwrap_or_else(|| Advance::whole(self.advance))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetricsTable {
    /// Bump on font, size or scale changes so frames can be matched to their fonts.
    pub epoch: u64,
    pub scale: f32,
    pub cell_w: u16,
    pub cell_h: u16,
    /// The baseline from the cell's top in pixels.
    pub baseline: u16,
    /// The font's advance in pixels, unrounded. 0 for `cell_w` ([`MetricsTable::advance`]).
    pub true_advance: f32,
    /// The size classes; 100 % is always present.
    pub sizes: SizeClasses,
    /// Keep prose advances at the default size even in scaled tables. Apply text and
    /// face scaling together using [`scaled_class`].
    pub prose: Option<Arc<ProseMetrics>>,
}

impl MetricsTable {
    pub fn fixed(cell_w: u16, cell_h: u16, baseline: u16) -> Self {
        let mut sizes = SmallVec::new();
        sizes.push(SizeMetrics {
            pct: 100,
            advance: cell_w,
            true_advance: None,
            ascent: baseline,
            descent: cell_h.saturating_sub(baseline),
            row_h: cell_h,
        });
        Self {
            epoch: 0,
            scale: 1.0,
            cell_w,
            cell_h,
            baseline,
            true_advance: 0.0,
            sizes,
            prose: None,
        }
    }

    pub fn advance(&self) -> f32 {
        self.grid().px()
    }

    pub fn grid(&self) -> Advance {
        Advance::of(self.true_advance, self.cell_w)
    }

    pub fn col_x(&self, col: u32) -> u32 {
        self.grid().col_x(col)
    }

    /// Returns the left edge and width between snapped column edges, in pixels.
    pub fn span(&self, col: u32, cells: u32) -> (u32, u32) {
        self.grid().span(col, cells)
    }

    pub fn cols_in(&self, px: u32) -> u32 {
        self.grid().cols_in(px)
    }

    pub fn col_at(&self, x: u32) -> u32 {
        self.grid().col_at(x)
    }

    /// The metrics of `pct`, or the default size's when the class is unknown.
    pub fn size(&self, pct: u16) -> SizeMetrics {
        let default = SizeMetrics {
            pct: 100,
            advance: self.cell_w,
            true_advance: Advance::new(self.true_advance),
            ascent: self.baseline,
            descent: self.cell_h.saturating_sub(self.baseline),
            row_h: self.cell_h,
        };
        self.sizes
            .iter()
            .copied()
            .find(|s| s.pct == pct)
            .unwrap_or(default)
    }

    /// The height of one cell at a measured size, including the scaled line gap.
    pub fn cell_height(&self, class: SizeMetrics) -> u16 {
        if class.pct == 100 {
            return self.cell_h;
        }
        let default = self.size(100);
        let gap = self.cell_h.saturating_sub(default.ascent + default.descent);
        class.ascent + class.descent + percent_of(gap, class.pct)
    }

    /// Compose face sizes with the text scale. Return `None` at 100 % or for an unmeasured size.
    pub fn scaled(&self, pct: u16) -> Option<MetricsTable> {
        if pct == 100 {
            return None;
        }
        let class = self.sizes.iter().find(|s| s.pct == pct)?;
        let cell_h = self.cell_height(*class);
        let sizes = self
            .sizes
            .iter()
            .filter_map(|relative| {
                let wanted = scaled_class(pct, relative.pct);
                let at = self.sizes.iter().find(|s| s.pct == wanted)?;
                Some(SizeMetrics {
                    pct: relative.pct,
                    row_h: cell_h.max(at.ascent + at.descent),
                    ..*at
                })
            })
            .collect();
        Some(MetricsTable {
            epoch: self.epoch,
            scale: self.scale,
            cell_w: class.advance.max(1),
            cell_h,
            baseline: class.ascent,
            // Rounding here would distort the font's proportions as text scales.
            true_advance: class.true_advance.map_or(0.0, Advance::px),
            prose: self.prose.clone(),
            sizes,
        })
    }
}

/// Positive finite advances compare and hash by their bits. Cache the reciprocal
/// to avoid division during layout and rendering.
#[derive(Clone, Copy, Debug)]
pub struct Advance {
    px: f32,
    per_px: f64,
}

impl PartialEq for Advance {
    fn eq(&self, other: &Self) -> bool {
        self.px.to_bits() == other.px.to_bits()
    }
}

impl Eq for Advance {}

impl std::hash::Hash for Advance {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.px.to_bits().hash(state);
    }
}

impl Advance {
    pub fn new(px: f32) -> Option<Advance> {
        (px.is_finite() && px > 0.0).then(|| Advance {
            px,
            per_px: 1.0 / f64::from(px),
        })
    }

    pub fn whole(cells: u16) -> Advance {
        let px = f32::from(cells.max(1));
        Advance {
            px,
            per_px: 1.0 / f64::from(px),
        }
    }

    pub fn of(true_advance: f32, cell_w: u16) -> Advance {
        Advance::new(true_advance).unwrap_or_else(|| Advance::whole(cell_w))
    }

    pub fn px(self) -> f32 {
        self.px
    }

    /// The pen of column `col`, unrounded: where a glyph of the column starts.
    pub fn pen(self, col: u32) -> f64 {
        f64::from(col) * f64::from(self.px())
    }

    pub fn is_whole(self) -> bool {
        self.px().fract() == 0.0
    }

    pub fn col_x(self, col: u32) -> u32 {
        snap(self.pen(col))
    }

    pub fn span(self, col: u32, cells: u32) -> (u32, u32) {
        let left = self.col_x(col);
        (left, self.col_x(col.saturating_add(cells)) - left)
    }

    /// How many whole columns fit in `px` pixels: the most whose snapped right edge is at or left of it.
    pub fn cols_in(self, px: u32) -> u32 {
        self.last_edge_at_or_left_of(px)
    }

    /// The fewest columns that cover `px` pixels: their snapped right edge at or right of it.
    pub fn cols_over(self, px: u32) -> u32 {
        // The first edge at or beyond px follows the last edge strictly before it.
        if px == 0 {
            0
        } else {
            self.cols_in(px - 1).saturating_add(1)
        }
    }

    pub fn col_at(self, x: u32) -> u32 {
        self.last_edge_at_or_left_of(x)
    }

    /// The column edge nearest the pixel `x`, the right one of two as near (a divider a pointer drags).
    pub fn nearest_edge(self, x: u32) -> u32 {
        let col = self.col_at(x);
        let next = col.saturating_add(1);
        if next > col && self.col_x(next) - x <= x - self.col_x(col) {
            next
        } else {
            col
        }
    }

    fn last_edge_at_or_left_of(self, x: u32) -> u32 {
        if self.px < 1.0 {
            // Any number of consecutive columns can snap to the same pixel.
            let (mut lo, mut hi) = (0, u32::MAX);
            while lo < hi {
                let mid = hi - (hi - lo) / 2;
                if self.col_x(mid) <= x {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            return lo;
        }
        let guess = (f64::from(x) * self.per_px) as u32;
        // For the renderer's columns (at least one pixel wide), rounding an edge by up to half
        // a pixel changes the guess by at most one column.
        let next = guess.saturating_add(1);
        if next > guess && self.col_x(next) <= x {
            next
        } else if guess > 0 && self.col_x(guess) > x {
            guess - 1
        } else {
            guess
        }
    }
}

/// Adding half a pixel before truncating avoids a library call to `round` on baseline x86-64.
fn snap(x: f64) -> u32 {
    (x + 0.5) as u32
}

pub const DEFAULT_PROSE_FAMILY: &str = "sans-serif";

/// Measure without kerning to match the renderer. Unmeasured characters take the
/// face's average advance per grid cell.
#[derive(Clone, Debug)]
pub struct ProseMetrics {
    /// The advances of each style, in [`ProseStyle::ALL`]'s order.
    styles: [Advances; 4],
    average: f32,
}

impl PartialEq for ProseMetrics {
    fn eq(&self, other: &Self) -> bool {
        self.average.to_bits() == other.average.to_bits() && self.styles == other.styles
    }
}

impl Eq for ProseMetrics {}

impl std::hash::Hash for ProseMetrics {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // Sample regular ASCII to keep hashing cheap. Equality still checks every style.
        self.average.to_bits().hash(state);
        for advance in &self.styles[ProseStyle::Regular as usize].ascii {
            advance.to_bits().hash(state);
        }
    }
}

#[derive(Clone, Debug)]
struct Advances {
    /// The advance of each printable ASCII character, `' '` first.
    ascii: [f32; 95],
    /// The advances of other measured characters, sorted by character.
    other: Box<[(char, f32)]>,
}

impl PartialEq for Advances {
    fn eq(&self, other: &Self) -> bool {
        let same = |a: f32, b: f32| a.to_bits() == b.to_bits();
        self.ascii.iter().zip(&other.ascii).all(|(&a, &b)| same(a, b))
            && self.other.len() == other.other.len()
            && self
                .other
                .iter()
                .zip(&other.other)
                .all(|(&(c, a), &(d, b))| c == d && same(a, b))
    }
}

impl Advances {
    /// `others` must be sorted and unique.
    fn measure(mut advance: impl FnMut(char) -> Option<f32>, others: &[char]) -> Self {
        let space = advance(' ').unwrap_or(0.0).max(0.0);
        let mut ascii = [space; 95];
        for (slot, byte) in ascii.iter_mut().zip(b' '..=b'~') {
            *slot = advance(char::from(byte)).unwrap_or(space).max(0.0);
        }
        let other = others
            .iter()
            .filter_map(|&c| Some((c, advance(c)?.max(0.0))))
            .collect();
        Self { ascii, other }
    }

    fn get(&self, c: char) -> Option<f32> {
        match c {
            ' '..='~' => Some(self.ascii[c as usize - 0x20]),
            _ => self
                .other
                .binary_search_by_key(&c, |&(c, _)| c)
                .ok()
                .map(|i| self.other[i].1),
        }
    }
}

impl ProseMetrics {
    pub fn measure(
        mut advance: impl FnMut(ProseStyle, char) -> Option<f32>,
        others: impl IntoIterator<Item = char>,
    ) -> Self {
        let mut others: Vec<char> = others.into_iter().filter(|c| !(' '..='~').contains(c)).collect();
        others.sort_unstable();
        others.dedup();
        let styles = ProseStyle::ALL.map(|style| Advances::measure(|c| advance(style, c), &others));
        let average = english_average(&styles[ProseStyle::Regular as usize].ascii);
        Self { styles, average }
    }

    pub fn advance(&self, style: ProseStyle, c: char, cells: u8, pct: u16) -> f32 {
        let at_100 = self.styles[style as usize]
            .get(c)
            .unwrap_or_else(|| self.average * f32::from(cells.max(1)));
        at_100 * f32::from(pct) / 100.0
    }

    /// Only the first character advances. Marks and joiners draw over it.
    pub fn cluster(&self, style: ProseStyle, cluster: &str, pct: u16) -> f32 {
        cluster.chars().next().map_or(0.0, |c| {
            self.advance(style, c, crate::cluster_cells(cluster), pct)
        })
    }

    pub fn average(&self, pct: u16) -> f32 {
        self.average * f32::from(pct) / 100.0
    }
}

/// English character frequencies per mille for the average advance.
const ENGLISH: [(u8, u16); 27] = [
    (b' ', 182),
    (b'a', 67),
    (b'b', 12),
    (b'c', 22),
    (b'd', 35),
    (b'e', 102),
    (b'f', 18),
    (b'g', 16),
    (b'h', 50),
    (b'i', 57),
    (b'j', 1),
    (b'k', 6),
    (b'l', 33),
    (b'm', 20),
    (b'n', 57),
    (b'o', 62),
    (b'p', 16),
    (b'q', 1),
    (b'r', 49),
    (b's', 53),
    (b't', 75),
    (b'u', 23),
    (b'v', 8),
    (b'w', 19),
    (b'x', 1),
    (b'y', 16),
    (b'z', 1),
];

fn english_average(ascii: &[f32; 95]) -> f32 {
    let (sum, weights) = ENGLISH
        .iter()
        .fold((0.0, 0.0), |(sum, weights), &(byte, weight)| {
            let w = f32::from(weight);
            (sum + ascii[usize::from(byte - b' ')] * w, weights + w)
        });
    sum / weights
}

fn percent_of(px: u16, pct: u16) -> u16 {
    u16::try_from((u32::from(px) * u32::from(pct) + 50) / 100).unwrap_or(u16::MAX)
}

/// Layout and rendering must round the combined text and face scale to the same class.
pub fn scaled_class(scale: u16, pct: u16) -> u16 {
    let nearest = (u32::from(scale) * u32::from(pct) / 100 + 5) / 10 * 10;
    let (smallest, largest) = SIZE_CLASS_RANGE;
    u16::try_from(nearest).map_or(largest, |class| class.clamp(smallest, largest))
}

impl Default for MetricsTable {
    fn default() -> Self {
        Self::fixed(8, 20, 15)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measured(cell_h: u16) -> MetricsTable {
        let mut table = MetricsTable::fixed(8, cell_h, 15);
        table.sizes = [
            (60, 5, 9, 3),
            (100, 8, 15, 5),
            (120, 10, 18, 6),
            (140, 12, 21, 6),
            (170, 14, 25, 8),
        ]
        .into_iter()
        .map(|(pct, advance, ascent, descent)| SizeMetrics {
            pct,
            advance,
            true_advance: None,
            ascent,
            descent,
            row_h: cell_h.max(ascent + descent),
        })
        .collect();
        table
    }

    fn at_true_advance() -> MetricsTable {
        MetricsTable {
            true_advance: 8.4,
            ..measured(20)
        }
    }

    #[test]
    fn columns_agree_with_their_snapped_edges() {
        for advance in [8.4, 8.6, 7.25, 9.0] {
            let table = MetricsTable {
                true_advance: advance,
                ..measured(20)
            };
            for col in 0..=200 {
                let edge = table.col_x(col);
                assert_eq!(table.cols_in(edge), col, "{advance}: cols_in({edge})");
                assert_eq!(table.col_at(edge), col, "{advance}: col_at({edge})");
                if edge > 0 && table.col_x(col - 1) < edge {
                    assert_eq!(table.cols_in(edge - 1), col - 1, "{advance}: cols_in({edge} - 1)");
                }
            }
        }
    }

    #[test]
    fn repeated_edges_give_the_first_covering_and_last_fitting_column() {
        let grid = Advance::new(0.125).unwrap();
        assert_eq!(grid.col_at(0), 3);
        assert_eq!(grid.cols_in(1), 11);
        assert_eq!(grid.cols_over(0), 0);
        assert_eq!(grid.cols_over(1), 4);
        assert_eq!(grid.cols_over(2), 12);
    }

    #[test]
    fn hits_far_right_saturate() {
        let table = MetricsTable::fixed(1, 20, 15);
        assert_eq!(table.col_at(u32::MAX), u32::MAX);
        assert_eq!(table.cols_in(u32::MAX), u32::MAX);
        let fine = MetricsTable {
            true_advance: 0.5,
            ..MetricsTable::default()
        };
        assert_eq!(fine.col_at(u32::MAX), u32::MAX);
    }

    fn at_true_advance_classes() -> MetricsTable {
        let mut table = at_true_advance();
        for class in &mut table.sizes {
            class.true_advance = Advance::new(8.4 * f32::from(class.pct) / 100.0);
        }
        table
    }

    #[test]
    fn every_step_of_the_text_scale_keeps_the_fonts_proportions() {
        let table = at_true_advance_classes();
        for pct in [60, 120, 140, 170] {
            let scaled = table.scaled(pct).expect("the class is measured");
            let ratio = scaled.advance() / table.advance();
            assert!(
                (ratio - f32::from(pct) / 100.0).abs() < 1e-4,
                "{pct} %: the advance is {}",
                scaled.advance()
            );
        }
        let scaled = table.scaled(140).expect("140 % is measured");
        assert_eq!(
            scaled.cell_w, 12,
            "the rounded cell stays for what is not a column"
        );
        assert_eq!(scaled.col_x(10), 118, "ten columns of 11.76 px");
        let fixed = measured(20).scaled(140).expect("140 % is measured");
        assert_eq!(
            fixed.advance(),
            12.0,
            "a fixed grid's class keeps its whole cells"
        );
        assert_eq!(fixed.col_x(10), 120);
    }

    #[test]
    fn a_grid_finds_the_edge_nearest_a_pixel() {
        let grid = Advance::new(8.4).expect("positive");
        let nearest: Vec<u32> = [0, 3, 4, 5, 12, 13, 20, 21]
            .iter()
            .map(|&x| grid.nearest_edge(x))
            .collect();
        assert_eq!(nearest, [0, 0, 1, 1, 1, 2, 2, 3], "edges at 0, 8, 17, 25");
        let rows = Advance::whole(20);
        assert_eq!(
            (rows.col_x(3), rows.col_at(59), rows.nearest_edge(10)),
            (60, 2, 1)
        );
        assert_eq!(
            (grid.cols_over(17), grid.cols_over(18), grid.cols_over(0)),
            (2, 3, 0)
        );
        assert_eq!(Advance::new(0.0), None);
        assert_eq!(Advance::of(0.0, 8), Advance::whole(8));
    }
}
