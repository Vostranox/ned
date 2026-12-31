// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Draw Powerline caps to the row edges. A font glyph's square bearing shows on translucent frames.
//! Fringe bitmap rows are eight bits wide, most significant bit first.
//! Diff marks and hatch spacing follow measurements from Zed.

use ned_display::{FringeBitmap, IconShape, VcsKind};

use super::Pattern;
use super::canvas::{Canvas, segment_distance};
use super::icons::{IconSprite, draw_icon};

pub(super) fn draw_powerline(canvas: &mut Canvas, c: char, t: u32) -> bool {
    let (w, h) = (canvas.width() as f32, canvas.height() as f32);
    let mid = h / 2.0;
    let stroke = t as f32;
    match u32::from(c) {
        0xe0b0 => canvas.fill_where(|x, y| x <= w * (1.0 - (y - mid).abs() / mid)),
        0xe0b2 => canvas.fill_where(|x, y| w - x <= w * (1.0 - (y - mid).abs() / mid)),
        0xe0b1 => canvas.stroke(stroke, |x, y| {
            segment_distance(x, y, (0.0, 0.0), (w, mid)).min(segment_distance(x, y, (w, mid), (0.0, h)))
        }),
        0xe0b3 => canvas.stroke(stroke, |x, y| {
            segment_distance(x, y, (w, 0.0), (0.0, mid)).min(segment_distance(x, y, (0.0, mid), (w, h)))
        }),
        0xe0b4 => canvas.fill_where(|x, y| ellipse(x, y - mid, w, mid) <= 1.0),
        0xe0b6 => canvas.fill_where(|x, y| ellipse(w - x, y - mid, w, mid) <= 1.0),
        0xe0b5 => canvas.stroke(stroke, |x, y| ellipse_distance(x, y - mid, w, mid)),
        0xe0b7 => canvas.stroke(stroke, |x, y| ellipse_distance(w - x, y - mid, w, mid)),
        0xe0b8 => canvas.fill_where(|x, y| x * h <= y * w),
        0xe0ba => canvas.fill_where(|x, y| (w - x) * h <= y * w),
        0xe0bc => canvas.fill_where(|x, y| x * h + y * w <= w * h),
        0xe0be => canvas.fill_where(|x, y| (w - x) * h + y * w <= w * h),
        0xe0b9 | 0xe0bf => canvas.stroke(stroke, |x, y| segment_distance(x, y, (0.0, 0.0), (w, h))),
        0xe0bb | 0xe0bd => canvas.stroke(stroke, |x, y| segment_distance(x, y, (w, 0.0), (0.0, h))),
        _ => return false,
    }
    true
}

fn ellipse(x: f32, y: f32, a: f32, b: f32) -> f32 {
    (x / a).powi(2) + (y / b).powi(2)
}

/// Dividing the implicit function by its gradient approximates distance near the ellipse.
fn ellipse_distance(x: f32, y: f32, a: f32, b: f32) -> f32 {
    if x < 0.0 {
        return f32::INFINITY;
    }
    let f = ellipse(x, y, a, b) - 1.0;
    let gradient = ((2.0 * x / (a * a)).powi(2) + (2.0 * y / (b * b)).powi(2)).sqrt();
    if gradient == 0.0 {
        f32::INFINITY
    } else {
        f.abs() / gradient
    }
}

pub(super) fn draw_underline(canvas: &mut Canvas, pattern: Pattern, t: u32) -> bool {
    let (w, h) = (canvas.width(), canvas.height());
    match pattern {
        Pattern::Wave => {
            let stroke = t as f32;
            let amplitude = (h as f32 - stroke).max(1.0) / 2.0;
            let period = w as f32;
            canvas.stroke(stroke, |x, y| {
                let phase = std::f32::consts::TAU * x / period;
                let centre = stroke / 2.0 + amplitude * (1.0 + phase.cos());
                let slope = -amplitude * std::f32::consts::TAU / period * phase.sin();
                (y - centre).abs() / (1.0 + slope * slope).sqrt()
            });
        }
        Pattern::Dots => {
            let mut x = 0;
            while x < w {
                canvas.rect((x, 0), (x + t, t), 255);
                x += 2 * t;
            }
        }
        Pattern::Dashes => canvas.rect((0, 0), (w.div_ceil(2), t), 255),
    }
    true
}

pub(crate) fn underline_height(pattern: Pattern, t: u8) -> u16 {
    let t = u16::from(t.max(1));
    match pattern {
        Pattern::Wave => 3 * t + 1,
        Pattern::Dots | Pattern::Dashes => t,
    }
}

/// Each stripe is two line widths thick and repeats every five stripe widths.
pub(crate) fn hatch_period(t: u8) -> u16 {
    10 * u16::from(t.max(1))
}

pub(super) fn draw_hatch(canvas: &mut Canvas, phase: u16, t: u32) -> bool {
    let period = u32::from(hatch_period(u8::try_from(t).unwrap_or(u8::MAX)));
    for y in 0..canvas.height() {
        for x in 0..canvas.width() {
            if (x + y + u32::from(phase)) % period < 2 * t {
                canvas.rect((x, y), (x + 1, y + 1), 255);
            }
        }
    }
    true
}

pub(super) fn draw_fringe(canvas: &mut Canvas, bitmap: FringeBitmap) -> bool {
    let (w, h) = (canvas.width(), canvas.height());
    let scale = (w / 8).max(1);
    if let FringeBitmap::Custom(id) = bitmap
        && let Some(mark) = ShapeMark::of(id)
    {
        draw_shape(canvas, mark);
        return true;
    }
    let Some(rows) = fringe_rows(bitmap) else {
        return false;
    };
    let left = w.saturating_sub(8 * scale) / 2;
    let top = h.saturating_sub(rows.len() as u32 * scale) / 2;
    for (r, bits) in rows.iter().enumerate() {
        for bit in 0..8 {
            if bits & (0x80 >> bit) != 0 {
                let x = left + bit * scale;
                let y = top + r as u32 * scale;
                canvas.rect((x, y), (x + scale, y + scale), 255);
            }
        }
    }
    true
}

/// Full-height bars join across rows. A wedge marks lines removed above the row.
pub(super) fn draw_vcs(canvas: &mut Canvas, kind: VcsKind, t: u32) -> bool {
    let w = canvas.width();
    if kind != VcsKind::Deleted {
        canvas.rect((0, 0), (t.clamp(1, w), canvas.height()), 255);
        return true;
    }
    let (wide, depth) = (w as f32, 0.75 * w as f32);
    canvas.fill_where(|x, y| x <= wide * (1.0 - y / depth));
    true
}

/// Custom fringe IDs for `ShapeMark` start here and follow declaration order.
pub const SHAPE_BASE: u16 = 0xff00;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShapeMark {
    WrapEnd,
    WrapStart,
    TruncLeft,
    TruncRight,
    Ellipsis,
    Error,
    Warning,
    Info,
    Bar,
    /// A gap and rounded top separate consecutive blame runs.
    BarStart,
}

impl ShapeMark {
    /// Every mark, in id order.
    pub const ALL: [ShapeMark; 10] = [
        ShapeMark::WrapEnd,
        ShapeMark::WrapStart,
        ShapeMark::TruncLeft,
        ShapeMark::TruncRight,
        ShapeMark::Ellipsis,
        ShapeMark::Error,
        ShapeMark::Warning,
        ShapeMark::Info,
        ShapeMark::Bar,
        ShapeMark::BarStart,
    ];

    pub fn id(self) -> u16 {
        SHAPE_BASE + self as u16
    }

    pub fn of(id: u16) -> Option<ShapeMark> {
        Self::ALL.into_iter().find(|m| m.id() == id)
    }
}

fn draw_bar(canvas: &mut Canvas, start: bool) {
    let (w, h) = (canvas.width() as f32, canvas.height() as f32);
    let width = (w * 3.0 / 8.0).round().max(2.0);
    let right = w - (w / 8.0).round().max(1.0);
    let left = right - width;
    if !start {
        // Whole pixels, so the rows of a run join without a seam.
        canvas.rect((left as u32, 0), (right as u32, h as u32), 255);
        return;
    }
    let radius = width / 2.0;
    let top = (h / 8.0).round().max(1.0);
    let middle = (left + right) / 2.0;
    canvas.fill_where(move |x, y| {
        let inside = (left..right).contains(&x) && y >= top;
        let corner = top + radius;
        inside && (y >= corner || (x - middle).powi(2) + (y - corner).powi(2) <= radius * radius)
    });
}

/// Distance to the lower-right quarter circle or its nearest endpoint, optionally mirrored.
fn quarter_distance(x: f32, y: f32, c: (f32, f32), r: f32, mirrored: bool) -> f32 {
    let dx = if mirrored { c.0 - x } else { x - c.0 };
    let dy = y - c.1;
    if dx >= 0.0 && dy >= 0.0 {
        return ((dx * dx + dy * dy).sqrt() - r).abs();
    }
    let end = |ex: f32, ey: f32| ((dx - ex).powi(2) + (dy - ey).powi(2)).sqrt();
    end(r, 0.0).min(end(0.0, r))
}

fn draw_shape(canvas: &mut Canvas, mark: ShapeMark) {
    let (w, h) = (canvas.width() as f32, canvas.height() as f32);
    let side = (w * 0.9).min(h * 0.45);
    let (x0, y0) = ((w - side) / 2.0, (h - side) / 2.0);
    let at = move |u: f32, v: f32| (x0 + u * side, y0 + v * side);
    let thickness = (side / 6.0).max(1.0);
    let seg = move |x: f32, y: f32, a: (f32, f32), b: (f32, f32)| {
        segment_distance(x, y, at(a.0, a.1), at(b.0, b.1))
    };
    match mark {
        ShapeMark::WrapEnd | ShapeMark::WrapStart => {
            // The arrow points into the text from either fringe (↩ at the end, ↪ at the start).
            let mirrored = mark == ShapeMark::WrapStart;
            let flip = move |u: f32| if mirrored { 1.0 - u } else { u };
            let corner = at(flip(0.55), 0.55);
            let radius = 0.25 * side;
            canvas.stroke(thickness, move |x, y| {
                let down = seg(x, y, (flip(0.8), 0.1), (flip(0.8), 0.55));
                let bottom = seg(x, y, (flip(0.55), 0.8), (flip(0.12), 0.8));
                let head = seg(x, y, (flip(0.12), 0.8), (flip(0.36), 0.58)).min(seg(
                    x,
                    y,
                    (flip(0.12), 0.8),
                    (flip(0.36), 1.02),
                ));
                let arc = quarter_distance(x, y, corner, radius, mirrored);
                down.min(bottom).min(head).min(arc)
            });
        }
        ShapeMark::TruncRight => canvas.stroke(thickness, move |x, y| {
            seg(x, y, (0.35, 0.18), (0.68, 0.5)).min(seg(x, y, (0.68, 0.5), (0.35, 0.82)))
        }),
        ShapeMark::TruncLeft => canvas.stroke(thickness, move |x, y| {
            seg(x, y, (0.65, 0.18), (0.32, 0.5)).min(seg(x, y, (0.32, 0.5), (0.65, 0.82)))
        }),
        ShapeMark::Ellipsis => {
            // The dots sit low in the square to suggest the text's baseline.
            let dots = [0.18, 0.5, 0.82].map(|u| at(u, 0.72));
            let r = 0.11 * side;
            canvas.fill_where(move |x, y| {
                dots.iter()
                    .any(|&(cx, cy)| (x - cx).powi(2) + (y - cy).powi(2) <= r * r)
            });
        }
        // Use the same severity icons in the fringe, compilation output and inline diagnostics.
        ShapeMark::Error | ShapeMark::Warning | ShapeMark::Info => {
            let shape = match mark {
                ShapeMark::Error => IconShape::Error,
                ShapeMark::Warning => IconShape::Warning,
                _ => IconShape::Info,
            };
            let size = side.round().max(4.0);
            let sprite = IconSprite {
                shape,
                frame: 0,
                size: size as u16,
                top: ((h - size) / 2.0).round().max(0.0) as u16,
            };
            draw_icon(canvas, sprite);
        }
        ShapeMark::Bar | ShapeMark::BarStart => draw_bar(canvas, mark == ShapeMark::BarStart),
    }
}

/// The rows of a fringe bitmap (Emacs' `fringe.c`).
fn fringe_rows(bitmap: FringeBitmap) -> Option<&'static [u8]> {
    Some(match bitmap {
        FringeBitmap::RightCurlyArrow => &[0x3c, 0x3e, 0x03, 0x27, 0x3f, 0x3e, 0x3c, 0x3e],
        FringeBitmap::LeftCurlyArrow => &[0x3c, 0x7c, 0xc0, 0xe4, 0xfc, 0x7c, 0x3c, 0x7c],
        FringeBitmap::RightArrow => &[0x18, 0x0c, 0x06, 0x3f, 0x3f, 0x06, 0x0c, 0x18],
        FringeBitmap::LeftArrow => &[0x18, 0x30, 0x60, 0xfc, 0xfc, 0x60, 0x30, 0x18],
        FringeBitmap::RightTriangle => &[0xc0, 0xf0, 0xf8, 0xfc, 0xfc, 0xf8, 0xf0, 0xc0],
        FringeBitmap::DoubleArrow => &[0xd8, 0x6c, 0x36, 0x1b, 0x36, 0x6c, 0xd8],
        FringeBitmap::FoldCollapsed => &[0x60, 0x30, 0x18, 0x0c, 0x18, 0x30, 0x60, 0x00],
        FringeBitmap::FoldExpanded => &[0x00, 0x82, 0xc6, 0x6c, 0x38, 0x10, 0x00, 0x00],
        FringeBitmap::Bookmark => &[0x7e, 0x7e, 0x7e, 0x7e, 0x7e, 0x7e, 0x66, 0x42],
        FringeBitmap::Vcs(_) | FringeBitmap::Custom(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::path::PathBuf;

    use super::*;

    fn coverage(canvas: Canvas) -> Vec<u8> {
        canvas.into_glyph().data
    }

    /// Keep the golden in `ned_core::face::fringe::WRAP_MARKS` order. This crate cannot depend on the core.
    fn fringe_art() -> String {
        const SHADES: &[u8] = b" .:-=+*#%@";
        let mut out = String::from("the wrap and truncation marks\n");
        let names = ["wrap end", "wrap start", "truncated left", "truncated right"];
        let marks = names
            .into_iter()
            .zip(ShapeMark::ALL.map(|m| FringeBitmap::Custom(m.id())));
        for (name, bitmap) in marks {
            for (w, h) in [(8u16, 20u16), (16, 40)] {
                let mut canvas = Canvas::new(w, h);
                assert!(draw_fringe(&mut canvas, bitmap), "{name} draws");
                let data = coverage(canvas);
                let _ = writeln!(out, "\n{name} {w}x{h}");
                for row in data.chunks(usize::from(w)) {
                    let line: String = row
                        .iter()
                        .map(|&c| char::from(SHADES[usize::from(c) * (SHADES.len() - 1) / 255]))
                        .collect();
                    let _ = writeln!(out, "|{line}|");
                }
            }
        }
        out
    }

    #[test]
    fn fringe_mark_sprites_match_their_golden() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/screen/ui/fringe.txt");
        let art = fringe_art();
        if std::env::var_os("NED_BLESS").is_some() {
            std::fs::write(&path, &art).expect("blessed");
            return;
        }
        let golden = std::fs::read_to_string(&path).expect("the golden; bless it with NED_BLESS=1");
        assert_eq!(art, golden, "the marks differ from {}", path.display());
    }
}
