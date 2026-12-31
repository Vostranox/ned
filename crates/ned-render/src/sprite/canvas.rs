// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Whole-pixel rectangles let lines and blocks meet their neighbours exactly.

use ned_platform::fonts::{GlyphContent, GlyphImage};

pub(super) struct Canvas {
    w: u32,
    h: u32,
    data: Vec<u8>,
}

/// Samples per pixel side of [`Canvas::fill_where`].
const SAMPLES: u32 = 4;

impl Canvas {
    pub fn new(w: u16, h: u16) -> Canvas {
        let (w, h) = (u32::from(w), u32::from(h));
        Canvas {
            w,
            h,
            data: vec![0; (w * h) as usize],
        }
    }

    pub fn width(&self) -> u32 {
        self.w
    }

    pub fn height(&self) -> u32 {
        self.h
    }

    /// Fills `[x0, x1) × [y0, y1)` with `coverage`, clipping to the canvas and keeping higher coverage.
    pub fn rect(&mut self, (x0, y0): (u32, u32), (x1, y1): (u32, u32), coverage: u8) {
        let (x1, y1) = (x1.min(self.w), y1.min(self.h));
        for y in y0..y1 {
            let row = (y * self.w) as usize;
            for x in x0..x1 {
                let px = &mut self.data[row + x as usize];
                *px = (*px).max(coverage);
            }
        }
    }

    pub fn stroke(&mut self, thickness: f32, distance: impl Fn(f32, f32) -> f32) {
        let half = thickness / 2.0;
        self.each(|x, y| (half + 0.5 - distance(x, y)).clamp(0.0, 1.0));
    }

    pub fn fill_where(&mut self, inside: impl Fn(f32, f32) -> bool) {
        self.fill_scaled(1.0, inside);
    }

    /// `alpha` is a fraction of full coverage (0–1).
    pub fn fill_scaled(&mut self, alpha: f32, inside: impl Fn(f32, f32) -> bool) {
        let step = 1.0 / SAMPLES as f32;
        self.each(|x, y| {
            let mut hits = 0;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = x - 0.5 + (sx as f32 + 0.5) * step;
                    let py = y - 0.5 + (sy as f32 + 0.5) * step;
                    hits += u32::from(inside(px, py));
                }
            }
            alpha * hits as f32 / (SAMPLES * SAMPLES) as f32
        });
    }

    /// Raises every pixel to `coverage(centre x, centre y)` (0–1).
    fn each(&mut self, coverage: impl Fn(f32, f32) -> f32) {
        for y in 0..self.h {
            for x in 0..self.w {
                let c = coverage(x as f32 + 0.5, y as f32 + 0.5);
                let value = (c * 255.0).round() as u8;
                let px = &mut self.data[(y * self.w + x) as usize];
                *px = (*px).max(value);
            }
        }
    }

    pub fn into_glyph(self) -> GlyphImage {
        GlyphImage {
            content: GlyphContent::Mask,
            width: self.w,
            height: self.h,
            left: 0,
            top: 0,
            data: self.data,
        }
    }
}

pub(super) fn centred(size: u32, k: u32) -> (u32, u32) {
    let start = size.saturating_sub(k) / 2;
    (start, start + k)
}

pub(super) fn segment_distance(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length_sq = dx * dx + dy * dy;
    let t = if length_sq == 0.0 {
        0.0
    } else {
        (((px - a.0) * dx + (py - a.1) * dy) / length_sq).clamp(0.0, 1.0)
    };
    let (cx, cy) = (a.0 + t * dx, a.1 + t * dy);
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}
