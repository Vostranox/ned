// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Glyph rasterization for the renderer. Pinned test fonts use swash on every platform.

use super::FaceData;

#[derive(Clone, Copy, Debug)]
pub struct RasterFont<'a> {
    pub data: &'a FaceData,
    pub index: u32,
    /// Rasterizers cache by face id. Never reuse it for another face in this process.
    pub id: u64,
    /// F2Dot14 coordinates in axis order, empty for the default instance.
    pub coords: &'a [i16],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphRequest {
    pub glyph: u16,
    /// Pixels per em.
    pub px: f32,
    /// How far right of its whole pixel the pen is, from 0 up to but not including 1.
    pub x_offset: f32,
    /// Colour glyphs keep their colours regardless of the mask type.
    pub lcd: bool,
    /// [`tone_of`] returns 0 (dark) to 4 (light). Use 0 without tone support.
    pub tone: u8,
}

pub const TONES: u8 = 5;

/// CoreText widens stems in steps as text gets lighter. Approximate those steps
/// by rounding linear Rec. 709 luminance to the nearest quarter.
pub fn tone_of(rgb: [u8; 3]) -> u8 {
    let linear = |c: u8| LINEAR[usize::from(c)];
    let y = 0.2126 * linear(rgb[0]) + 0.7152 * linear(rgb[1]) + 0.0722 * linear(rgb[2]);
    (y * 4.0).round().clamp(0.0, 4.0) as u8
}

/// Precompute the sRGB conversion because the painter needs it for every smoothed glyph.
const LINEAR: [f32; 256] = {
    let mut table = [0.0; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = srgb_to_linear(i as f64 / 255.0) as f32;
        i += 1;
    }
    table
};

/// Compute x² · (x²)^⅕ for x^2.4 because `powf` cannot run at compile time.
const fn srgb_to_linear(c: f64) -> f64 {
    if c <= 0.040_45 {
        c / 12.92
    } else {
        let x = (c + 0.055) / 1.055;
        x * x * fifth_root(x * x)
    }
}

/// For `0 < v <= 1`, Newton's method starting at 1 converges from above.
const fn fifth_root(v: f64) -> f64 {
    let mut y = 1.0;
    let mut i = 0;
    while i < 64 {
        y = (4.0 * y + v / (y * y * y * y)) / 5.0;
        i += 1;
    }
    y
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlyphContent {
    /// A coverage per pixel (one byte each).
    Mask,
    /// Four bytes per pixel. RGB hold left, middle and right coverage. A is unused.
    Lcd,
    /// A colour glyph, RGBA with premultiplied alpha.
    Color,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlyphImage {
    pub content: GlyphContent,
    pub width: u32,
    pub height: u32,
    /// The bitmap's left edge right of the pen position.
    pub left: i32,
    /// The bitmap's top edge above the baseline.
    pub top: i32,
    /// The pixels, row by row from the top.
    pub data: Vec<u8>,
}

/// Each rasterizing thread keeps its own face and outline caches.
pub trait GlyphRasterizer {
    fn hinting(&self) -> bool;

    fn set_hinting(&mut self, hinting: bool);

    /// Whether glyph coverage depends on text colour.
    fn tones(&self) -> bool {
        false
    }

    /// `None` for a blank glyph or one the rasterizer cannot draw.
    fn rasterize(&mut self, font: &RasterFont<'_>, glyph: &GlyphRequest) -> Option<GlyphImage>;
}
