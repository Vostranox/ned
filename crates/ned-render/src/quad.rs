// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The quad shader expects 32-byte instances. Zero-sized quads pad unused row slots.

use bytemuck::{Pod, Zeroable};
use ned_display::Rgba;

/// Must match the shader's `kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuadKind {
    Rect = 0,
    /// Tinted mask without text coverage correction.
    Mask = 1,
    Color = 2,
    RoundRect = 3,
    Shadow = 4,
    /// Grayscale mask with gamma and contrast correction.
    Text = 5,
    /// Per-channel coverage from the RGBA atlas.
    Lcd = 6,
    Spinner = 7,
}

/// How far a shadow's gaussian tail reaches beyond its rectangle, in blur radii.
pub const SHADOW_REACH: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct Quad {
    /// x, y, width and height in physical pixels from the frame's top-left corner.
    pub rect: [f32; 4],
    /// The atlas texels of a glyph: x, y, width, height.
    /// Rounded rectangles reuse these fields for radius, border width and packed border colour.
    /// Shadows use the first two for corner radius and blur.
    pub uv: [u16; 4],
    pub color: u32,
    /// A [`QuadKind`] in the low byte, the atlas page of a glyph above it.
    pub kind: u32,
}

const _: () = assert!(size_of::<Quad>() == 32);

impl Quad {
    pub fn rect(x: i32, y: i32, w: u32, h: u32, color: Rgba) -> Quad {
        Quad {
            rect: [x as f32, y as f32, w as f32, h as f32],
            uv: [0; 4],
            color: pack(color),
            kind: QuadKind::Rect as u32,
        }
    }

    pub fn glyph(x: i32, y: i32, uv: [u16; 4], kind: QuadKind, page: u8, color: Rgba) -> Quad {
        Quad {
            rect: [x as f32, y as f32, f32::from(uv[2]), f32::from(uv[3])],
            uv,
            color: pack(color),
            kind: kind as u32 | u32::from(page) << 8,
        }
    }

    /// Keep the original cell height above the page bits. Clipping can shorten `uv`
    /// but the shader still needs the sheet's full row stride.
    pub fn spinner(x: i32, y: i32, uv: [u16; 4], page: u8, color: Rgba) -> Quad {
        let mut quad = Self::glyph(x, y, uv, QuadKind::Spinner, page, color);
        quad.kind |= u32::from(uv[3]) << 16;
        quad
    }

    pub fn round_rect(
        (x, y, w, h): (i32, i32, u32, u32),
        radius: u16,
        fill: Rgba,
        border: Option<(Rgba, u16)>,
    ) -> Quad {
        let (border_color, width) = border.map_or((0, 0), |(color, width)| (pack(color), width));
        Quad {
            rect: [x as f32, y as f32, w as f32, h as f32],
            uv: [radius, width, border_color as u16, (border_color >> 16) as u16],
            color: pack(fill),
            kind: QuadKind::RoundRect as u32,
        }
    }

    /// `blur` is the Gaussian's standard deviation in pixels.
    pub fn shadow((x, y, w, h): (i32, i32, u32, u32), radius: u16, blur: u16, color: Rgba) -> Quad {
        let reach = (SHADOW_REACH * u32::from(blur)) as f32;
        Quad {
            rect: [
                x as f32 - reach,
                y as f32 - reach,
                w as f32 + 2.0 * reach,
                h as f32 + 2.0 * reach,
            ],
            uv: [radius, blur, 0, 0],
            color: pack(color),
            kind: QuadKind::Shadow as u32,
        }
    }

    /// Keep intersecting shadows whole. Glyphs map one texel to one pixel.
    pub fn clip_rows(&mut self, top: f32, bottom: f32) -> bool {
        let [_, y, _, h] = self.rect;
        if y >= top && y + h <= bottom {
            return true;
        }
        let (y0, y1) = (y.max(top), (y + h).min(bottom));
        if y0 >= y1 {
            return false;
        }
        if self.kind == QuadKind::Shadow as u32 {
            return true;
        }
        if self.kind & 0xff == QuadKind::RoundRect as u32 {
            // Store the clipped margins in the 24 page bits so the shader can preserve the original corners.
            let above = ((y0 - y) as u32 + ((self.kind >> 8) & 0xfff)).min(0xfff);
            let below = ((y + h - y1) as u32 + (self.kind >> 20)).min(0xfff);
            self.kind = QuadKind::RoundRect as u32 | (above << 8) | (below << 20);
        } else if self.kind != QuadKind::Rect as u32 {
            self.uv[1] += (y0 - y) as u16;
            self.uv[3] = (y1 - y0) as u16;
        }
        self.rect[1] = y0;
        self.rect[3] = y1 - y0;
        true
    }
}

/// Packs a colour as the shader unpacks it (`unpack4x8unorm`: red in the low byte).
pub fn pack(c: Rgba) -> u32 {
    u32::from_le_bytes([c.r, c.g, c.b, c.a])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipping_cuts_rectangles_and_glyph_texels_alike() {
        let black = Rgba::rgb(0, 0, 0);
        let mut inside = Quad::rect(0, 10, 8, 20, black);
        assert!(inside.clip_rows(0.0, 40.0));
        assert_eq!(inside.rect, [0.0, 10.0, 8.0, 20.0]);
        let mut rect = Quad::rect(0, 10, 8, 20, black);
        assert!(rect.clip_rows(15.0, 25.0));
        assert_eq!((rect.rect, rect.uv), ([0.0, 15.0, 8.0, 10.0], [0; 4]));
        let mut glyph = Quad::glyph(3, 10, [100, 50, 7, 12], QuadKind::Mask, 0, black);
        assert!(glyph.clip_rows(12.0, 18.0));
        assert_eq!(glyph.rect, [3.0, 12.0, 7.0, 6.0]);
        assert_eq!(glyph.uv, [100, 52, 7, 6]);
        let mut spinner = Quad::spinner(3, 10, [100, 50, 7, 12], 2, black);
        assert!(spinner.clip_rows(12.0, 18.0));
        assert_eq!(spinner.uv, glyph.uv);
        assert_eq!(spinner.kind >> 16, 12, "the sheet keeps its full row height");
        let mut below = Quad::glyph(3, 60, [0, 0, 7, 12], QuadKind::Color, 1, black);
        assert!(!below.clip_rows(0.0, 60.0), "nothing of it is left");
        let mut shape = Quad::round_rect((0, 10, 8, 20), 4, black, None);
        assert!(shape.clip_rows(15.0, 25.0));
        assert_eq!(shape.rect, [0.0, 15.0, 8.0, 10.0]);
        assert_eq!(shape.kind >> 8, 5 | (5 << 12));
    }
}
