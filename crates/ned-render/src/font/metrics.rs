// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compute metrics at the physical size. Rounded cell dimensions don't scale linearly.
//! Layout uses the unrounded advance to keep columns in proportion.

use ned_display::{Advance, MAX_SIZE_CLASSES, MetricsTable, SIZE_CLASS_RANGE, SizeClasses, SizeMetrics};

fn positive_or(value: f32, fallback: f32) -> f32 {
    if value > 0.0 { value } else { fallback }
}

/// Percentages of the default size, bounded by the text scale range.
pub const SIZE_CLASSES: [u16; MAX_SIZE_CLASSES] = {
    let mut classes = [0; MAX_SIZE_CLASSES];
    let mut k = 0;
    while k < MAX_SIZE_CLASSES {
        classes[k] = SIZE_CLASS_RANGE.0 + 10 * k as u16;
        k += 1;
    }
    assert!(classes[MAX_SIZE_CLASSES - 1] == SIZE_CLASS_RANGE.1);
    classes
};

/// The grid of one font size, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellMetrics {
    pub px: f32,
    /// The cell width: the advance rounded.
    pub cell_w: u16,
    /// The advance of `M`, unrounded: the font's true column width.
    pub advance: f32,
    pub cell_h: u16,
    /// The baseline from the cell's top.
    pub baseline: u16,
    pub ascent: u16,
    pub descent: u16,
    /// The top of an underline, below the baseline.
    pub underline: u16,
    /// The top of a strike-through, above the baseline.
    pub strike: u16,
    pub stroke: u16,
    /// Icons scale from the unrounded x-height and cap height.
    pub x_height: f32,
    pub cap_height: f32,
}

/// The font-wide metrics of a face, in font units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FaceMetrics {
    pub units_per_em: f32,
    pub ascent: f32,
    /// Descent below the baseline (positive).
    pub descent: f32,
    pub leading: f32,
    pub m_advance: f32,
    /// The top of an underline relative to the baseline (negative: below).
    pub underline_offset: f32,
    pub strikeout_offset: f32,
    pub stroke_size: f32,
    /// Missing OS/2 heights read as zero.
    pub x_height: f32,
    pub cap_height: f32,
}

impl FaceMetrics {
    pub fn cell(&self, px: f32) -> CellMetrics {
        let scale = px / self.units_per_em.max(1.0);
        let ascent = (self.ascent * scale).ceil();
        let descent = (self.descent * scale).ceil();
        let leading = (self.leading * scale).max(0.0);
        CellMetrics {
            px,
            cell_w: pixels((self.m_advance * scale).round().max(1.0)),
            advance: (self.m_advance * scale).max(1.0),
            cell_h: pixels((ascent + descent + leading).round().max(1.0)),
            baseline: pixels(ascent),
            ascent: pixels(ascent),
            descent: pixels(descent),
            underline: pixels((-self.underline_offset * scale).round().max(1.0)),
            strike: pixels((self.strikeout_offset * scale).round().max(1.0)),
            stroke: pixels((self.stroke_size * scale).round().max(1.0)),
            // Typical proportions of a font that leaves them out of its OS/2 table.
            x_height: positive_or(self.x_height, self.units_per_em * 0.5) * scale,
            cap_height: positive_or(self.cap_height, self.units_per_em * 0.7) * scale,
        }
    }

    pub fn table(&self, px: f32, scale: f32, epoch: u64) -> MetricsTable {
        let base = self.cell(px);
        let sizes: SizeClasses = SIZE_CLASSES
            .iter()
            .map(|&pct| {
                let class = self.cell(class_px(px, pct));
                SizeMetrics {
                    pct,
                    advance: class.cell_w,
                    true_advance: Advance::new(class.advance),
                    ascent: class.ascent,
                    descent: class.descent,
                    row_h: base.cell_h.max(class.ascent + class.descent),
                }
            })
            .collect();
        MetricsTable {
            epoch,
            scale,
            cell_w: base.cell_w,
            cell_h: base.cell_h,
            baseline: base.baseline,
            true_advance: base.advance,
            sizes,
            prose: None,
        }
    }
}

/// Keep fractional sizes through layout. Glyph cache keys use 1/64 px.
pub fn class_px(px: f32, pct: u16) -> f32 {
    if pct == 100 {
        px
    } else {
        px * f32::from(pct) / 100.0
    }
}

fn pixels(v: f32) -> u16 {
    v.clamp(0.0, f32::from(u16::MAX)) as u16
}

#[cfg(test)]
mod tests {
    use ned_display::scaled_class;

    use super::*;

    fn jetbrains_mono() -> FaceMetrics {
        FaceMetrics {
            units_per_em: 1000.0,
            ascent: 1020.0,
            descent: 300.0,
            leading: 0.0,
            m_advance: 600.0,
            underline_offset: -100.0,
            strikeout_offset: 250.0,
            stroke_size: 50.0,
            x_height: 550.0,
            cap_height: 730.0,
        }
    }

    #[test]
    fn a_sized_face_in_scaled_text_is_laid_out_at_the_size_it_draws_at() {
        let face = jetbrains_mono();
        let table = face.table(14.0, 1.0, 3);
        let drawn = |scale, pct| class_px(14.0, scaled_class(scale, pct));
        assert!((drawn(200, 120) - 33.6).abs() < 1e-4, "the 240 % class");
        assert_eq!(drawn(500, 120), 70.0, "the largest class, not 84 px");
        for scale in SIZE_CLASSES.into_iter().filter(|&s| s != 100) {
            let scaled = table.scaled(scale).expect("every step is measured");
            for pct in [50, 80, 90, 110, 120, 150, 200] {
                let cell = face.cell(drawn(scale, pct));
                let laid_out = scaled.size(pct);
                assert_eq!(
                    (laid_out.advance, laid_out.true_advance, laid_out.ascent),
                    (cell.cell_w, Advance::new(cell.advance), cell.ascent),
                    "{pct} % at {scale} %"
                );
            }
        }
    }
}
