// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Box arms reach the cell edges so neighbouring lines join. Uniform shade coverage avoids tile seams.

use super::canvas::{Canvas, centred, segment_distance};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm {
    None,
    Light,
    Heavy,
    Double,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Arms {
    left: Arm,
    right: Arm,
    up: Arm,
    down: Arm,
}

/// The arms of U+2500–U+254B, two bits each in left, right, up, down order. 1 is light, 2 heavy.
/// Dashes are plain lines in the table. [`dashes`] identifies them for [`draw_dashes`].
const SOLID: [u8; 76] = [
    arms(1, 1, 0, 0),
    arms(2, 2, 0, 0),
    arms(0, 0, 1, 1),
    arms(0, 0, 2, 2),
    arms(1, 1, 0, 0),
    arms(2, 2, 0, 0),
    arms(0, 0, 1, 1),
    arms(0, 0, 2, 2),
    arms(1, 1, 0, 0),
    arms(2, 2, 0, 0),
    arms(0, 0, 1, 1),
    arms(0, 0, 2, 2),
    // ┌ ┍ ┎ ┏ ┐ ┑ ┒ ┓
    arms(0, 1, 0, 1),
    arms(0, 2, 0, 1),
    arms(0, 1, 0, 2),
    arms(0, 2, 0, 2),
    arms(1, 0, 0, 1),
    arms(2, 0, 0, 1),
    arms(1, 0, 0, 2),
    arms(2, 0, 0, 2),
    // └ ┕ ┖ ┗ ┘ ┙ ┚ ┛
    arms(0, 1, 1, 0),
    arms(0, 2, 1, 0),
    arms(0, 1, 2, 0),
    arms(0, 2, 2, 0),
    arms(1, 0, 1, 0),
    arms(2, 0, 1, 0),
    arms(1, 0, 2, 0),
    arms(2, 0, 2, 0),
    // ├ ┝ ┞ ┟ ┠ ┡ ┢ ┣
    arms(0, 1, 1, 1),
    arms(0, 2, 1, 1),
    arms(0, 1, 2, 1),
    arms(0, 1, 1, 2),
    arms(0, 1, 2, 2),
    arms(0, 2, 2, 1),
    arms(0, 2, 1, 2),
    arms(0, 2, 2, 2),
    // ┤ ┥ ┦ ┧ ┨ ┩ ┪ ┫
    arms(1, 0, 1, 1),
    arms(2, 0, 1, 1),
    arms(1, 0, 2, 1),
    arms(1, 0, 1, 2),
    arms(1, 0, 2, 2),
    arms(2, 0, 2, 1),
    arms(2, 0, 1, 2),
    arms(2, 0, 2, 2),
    // ┬ ┭ ┮ ┯ ┰ ┱ ┲ ┳
    arms(1, 1, 0, 1),
    arms(2, 1, 0, 1),
    arms(1, 2, 0, 1),
    arms(2, 2, 0, 1),
    arms(1, 1, 0, 2),
    arms(2, 1, 0, 2),
    arms(1, 2, 0, 2),
    arms(2, 2, 0, 2),
    // ┴ ┵ ┶ ┷ ┸ ┹ ┺ ┻
    arms(1, 1, 1, 0),
    arms(2, 1, 1, 0),
    arms(1, 2, 1, 0),
    arms(2, 2, 1, 0),
    arms(1, 1, 2, 0),
    arms(2, 1, 2, 0),
    arms(1, 2, 2, 0),
    arms(2, 2, 2, 0),
    // ┼ ┽ ┾ ┿ ╀ ╁ ╂ ╃ ╄ ╅ ╆ ╇ ╈ ╉ ╊ ╋
    arms(1, 1, 1, 1),
    arms(2, 1, 1, 1),
    arms(1, 2, 1, 1),
    arms(2, 2, 1, 1),
    arms(1, 1, 2, 1),
    arms(1, 1, 1, 2),
    arms(1, 1, 2, 2),
    arms(2, 1, 2, 1),
    arms(1, 2, 2, 1),
    arms(2, 1, 1, 2),
    arms(1, 2, 1, 2),
    arms(2, 2, 2, 1),
    arms(2, 2, 1, 2),
    arms(2, 1, 2, 2),
    arms(1, 2, 2, 2),
    arms(2, 2, 2, 2),
];

/// The arms of U+2550–U+256C; 3 is double.
const DOUBLE: [u8; 29] = [
    // ═ ║ ╒ ╓ ╔ ╕ ╖ ╗
    arms(3, 3, 0, 0),
    arms(0, 0, 3, 3),
    arms(0, 3, 0, 1),
    arms(0, 1, 0, 3),
    arms(0, 3, 0, 3),
    arms(3, 0, 0, 1),
    arms(1, 0, 0, 3),
    arms(3, 0, 0, 3),
    // ╘ ╙ ╚ ╛ ╜ ╝
    arms(0, 3, 1, 0),
    arms(0, 1, 3, 0),
    arms(0, 3, 3, 0),
    arms(3, 0, 1, 0),
    arms(1, 0, 3, 0),
    arms(3, 0, 3, 0),
    // ╞ ╟ ╠ ╡ ╢ ╣
    arms(0, 3, 1, 1),
    arms(0, 1, 3, 3),
    arms(0, 3, 3, 3),
    arms(3, 0, 1, 1),
    arms(1, 0, 3, 3),
    arms(3, 0, 3, 3),
    // ╤ ╥ ╦ ╧ ╨ ╩ ╪ ╫ ╬
    arms(3, 3, 0, 1),
    arms(1, 1, 0, 3),
    arms(3, 3, 0, 3),
    arms(3, 3, 1, 0),
    arms(1, 1, 3, 0),
    arms(3, 3, 3, 0),
    arms(3, 3, 1, 1),
    arms(1, 1, 3, 3),
    arms(3, 3, 3, 3),
];

/// The arms of U+2574–U+257F: half lines and mixed weights.
const HALVES: [u8; 12] = [
    arms(1, 0, 0, 0),
    arms(0, 0, 1, 0),
    arms(0, 1, 0, 0),
    arms(0, 0, 0, 1),
    arms(2, 0, 0, 0),
    arms(0, 0, 2, 0),
    arms(0, 2, 0, 0),
    arms(0, 0, 0, 2),
    arms(1, 2, 0, 0),
    arms(0, 0, 1, 2),
    arms(2, 1, 0, 0),
    arms(0, 0, 2, 1),
];

const fn arms(left: u8, right: u8, up: u8, down: u8) -> u8 {
    left | right << 2 | up << 4 | down << 6
}

impl Arms {
    fn decode(bits: u8) -> Arms {
        let arm = |shift: u8| match bits >> shift & 3 {
            0 => Arm::None,
            1 => Arm::Light,
            2 => Arm::Heavy,
            _ => Arm::Double,
        };
        Arms {
            left: arm(0),
            right: arm(2),
            up: arm(4),
            down: arm(6),
        }
    }
}

pub(super) fn draw_box(canvas: &mut Canvas, c: char, t: u32) -> bool {
    let code = u32::from(c);
    if let Some((vertical, heavy, count)) = dashes(code) {
        draw_dashes(canvas, vertical, if heavy { heavy_of(t) } else { t }, count);
        return true;
    }
    let table = |table: &[u8], first: u32| table.get((code - first) as usize).copied();
    let bits = match code {
        0x2500..=0x254b => table(&SOLID, 0x2500),
        0x2550..=0x256c => table(&DOUBLE, 0x2550),
        0x2574..=0x257f => table(&HALVES, 0x2574),
        0x256d..=0x2570 => {
            draw_arc(canvas, code, t);
            return true;
        }
        0x2571..=0x2573 => {
            draw_diagonals(canvas, code, t);
            return true;
        }
        _ => None,
    };
    match bits {
        Some(bits) => {
            draw_arms(canvas, Arms::decode(bits), t);
            true
        }
        None => false,
    }
}

fn heavy_of(t: u32) -> u32 {
    2 * t
}

/// The four edges of a double line in `size` pixels: two lines `t` thick with a gap of `t`.
fn double_edges(size: u32, t: u32) -> [u32; 4] {
    let start = size.saturating_sub(3 * t) / 2;
    [start, start + t, start + 2 * t, start + 3 * t]
}

/// A light arm must cover a heavy crossing. At a double corner the outer line wraps
/// around and the inner line stops at the crossing's inner line.
fn draw_arms(canvas: &mut Canvas, arms: Arms, t: u32) {
    let (w, h) = (canvas.width(), canvas.height());
    let thick = |arm| match arm {
        Arm::Light => t,
        Arm::Heavy => heavy_of(t),
        Arm::None | Arm::Double => 0,
    };
    let vk = thick(arms.up).max(thick(arms.down));
    let hk = thick(arms.left).max(thick(arms.right));
    let [x1, x2, x3, x4] = double_edges(w, t);
    let [y1, y2, y3, y4] = double_edges(h, t);
    let (up2, down2) = (arms.up == Arm::Double, arms.down == Arm::Double);
    let (left2, right2) = (arms.left == Arm::Double, arms.right == Arm::Double);

    // Where a single horizontal arm ends (left) or starts (right) against the vertical arms.
    let h_end = |k: u32| match (up2, down2) {
        (true, true) => x2,
        (true, false) | (false, true) => x4,
        _ if vk > 0 => centred(w, vk).1,
        _ => centred(w, k).1,
    };
    let h_start = |k: u32| match (up2, down2) {
        (true, true) => x3,
        (true, false) | (false, true) => x1,
        _ if vk > 0 => centred(w, vk).0,
        _ => centred(w, k).0,
    };
    let v_end = |k: u32| match (left2, right2) {
        (true, true) => y2,
        (true, false) | (false, true) => y4,
        _ if hk > 0 => centred(h, hk).1,
        _ => centred(h, k).1,
    };
    let v_start = |k: u32| match (left2, right2) {
        (true, true) => y3,
        (true, false) | (false, true) => y1,
        _ if hk > 0 => centred(h, hk).0,
        _ => centred(h, k).0,
    };
    let toward = |inner: bool, outer: bool, inner_edge: u32, outer_edge: u32, single: u32| {
        if inner {
            inner_edge
        } else if outer {
            outer_edge
        } else {
            single
        }
    };

    match arms.left {
        Arm::None => {}
        Arm::Double => {
            let top = toward(up2, down2, x2, x4, centred(w, vk).1);
            let bottom = toward(down2, up2, x2, x4, centred(w, vk).1);
            canvas.rect((0, y1), (top, y2), 255);
            canvas.rect((0, y3), (bottom, y4), 255);
        }
        arm => {
            let k = thick(arm);
            let (y0, y1) = centred(h, k);
            canvas.rect((0, y0), (h_end(k), y1), 255);
        }
    }
    match arms.right {
        Arm::None => {}
        Arm::Double => {
            let top = toward(up2, down2, x3, x1, centred(w, vk).0);
            let bottom = toward(down2, up2, x3, x1, centred(w, vk).0);
            canvas.rect((top, y1), (w, y2), 255);
            canvas.rect((bottom, y3), (w, y4), 255);
        }
        arm => {
            let k = thick(arm);
            let (y0, y1) = centred(h, k);
            canvas.rect((h_start(k), y0), (w, y1), 255);
        }
    }
    match arms.up {
        Arm::None => {}
        Arm::Double => {
            let left = toward(left2, right2, y2, y4, centred(h, hk).1);
            let right = toward(right2, left2, y2, y4, centred(h, hk).1);
            canvas.rect((x1, 0), (x2, left), 255);
            canvas.rect((x3, 0), (x4, right), 255);
        }
        arm => {
            let k = thick(arm);
            let (x0, x1) = centred(w, k);
            canvas.rect((x0, 0), (x1, v_end(k)), 255);
        }
    }
    match arms.down {
        Arm::None => {}
        Arm::Double => {
            let left = toward(left2, right2, y3, y1, centred(h, hk).0);
            let right = toward(right2, left2, y3, y1, centred(h, hk).0);
            canvas.rect((x1, left), (x2, h), 255);
            canvas.rect((x3, right), (x4, h), 255);
        }
        arm => {
            let k = thick(arm);
            let (x0, x1) = centred(w, k);
            canvas.rect((x0, v_start(k)), (x1, h), 255);
        }
    }
}

/// The dashed lines: (vertical, heavy, dashes) of U+2504–U+250B and U+254C–U+254F.
fn dashes(code: u32) -> Option<(bool, bool, u32)> {
    let (offset, count) = match code {
        0x2504..=0x2507 => (code - 0x2504, 3),
        0x2508..=0x250b => (code - 0x2508, 4),
        0x254c..=0x254f => (code - 0x254c, 2),
        _ => return None,
    };
    Some((offset >= 2, offset % 2 == 1, count))
}

/// Use half of each interval for ink so the dash spacing repeats across cell boundaries.
fn draw_dashes(canvas: &mut Canvas, vertical: bool, k: u32, count: u32) {
    let length = if vertical { canvas.height() } else { canvas.width() };
    let across = if vertical { canvas.width() } else { canvas.height() };
    let (a0, a1) = centred(across, k);
    for i in 0..count {
        let start = (i * length).div_ceil(count);
        let end = start + (length / count).div_ceil(2).max(1);
        if vertical {
            canvas.rect((a0, start), (a1, end), 255);
        } else {
            canvas.rect((start, a0), (end, a1), 255);
        }
    }
}

fn draw_arc(canvas: &mut Canvas, code: u32, t: u32) {
    let (w, h) = (canvas.width() as f32, canvas.height() as f32);
    let half = t as f32 / 2.0;
    let xc = centred(canvas.width(), t).0 as f32 + half;
    let yc = centred(canvas.height(), t).0 as f32 + half;
    // Horizontal and vertical arm directions, positive right and down.
    let (sx, sy): (f32, f32) = match code {
        0x256d => (1.0, 1.0),
        0x256e => (-1.0, 1.0),
        0x256f => (-1.0, -1.0),
        _ => (1.0, -1.0),
    };
    let room_x = if sx > 0.0 { w - xc } else { xc };
    let room_y = if sy > 0.0 { h - yc } else { yc };
    let r = room_x.min(room_y);
    let centre = (xc + sx * r, yc + sy * r);
    let edge_y = if sy > 0.0 { h } else { 0.0 };
    let edge_x = if sx > 0.0 { w } else { 0.0 };
    canvas.stroke(t as f32, |px, py| {
        let vertical = segment_distance(px, py, (xc, edge_y), (xc, centre.1));
        let horizontal = segment_distance(px, py, (centre.0, yc), (edge_x, yc));
        let (dx, dy) = (px - centre.0, py - centre.1);
        // The arc is the quarter of the circle that faces the cell's centre.
        let on_arc = dx * sx <= 0.0 && dy * sy <= 0.0;
        let arc = if on_arc {
            ((dx * dx + dy * dy).sqrt() - r).abs()
        } else {
            f32::INFINITY
        };
        vertical.min(horizontal).min(arc)
    });
}

fn draw_diagonals(canvas: &mut Canvas, code: u32, t: u32) {
    let (w, h) = (canvas.width() as f32, canvas.height() as f32);
    let rising = code != 0x2572;
    let falling = code != 0x2571;
    canvas.stroke(t as f32, |px, py| {
        let up = if rising {
            segment_distance(px, py, (w, 0.0), (0.0, h))
        } else {
            f32::INFINITY
        };
        let down = if falling {
            segment_distance(px, py, (0.0, 0.0), (w, h))
        } else {
            f32::INFINITY
        };
        up.min(down)
    });
}

pub(super) fn draw_block(canvas: &mut Canvas, c: char) -> bool {
    let (w, h) = (canvas.width(), canvas.height());
    let (mx, my) = (w / 2, h / 2);
    let eighths_down = |n: u32| h - (n * h + 4) / 8;
    let eighths_across = |n: u32| (n * w + 4) / 8;
    match u32::from(c) {
        0x2580 => canvas.rect((0, 0), (w, my), 255),
        code @ 0x2581..=0x2587 => canvas.rect((0, eighths_down(code - 0x2580)), (w, h), 255),
        0x2588 => canvas.rect((0, 0), (w, h), 255),
        code @ 0x2589..=0x258f => canvas.rect((0, 0), (eighths_across(0x2590 - code), h), 255),
        0x2590 => canvas.rect((mx, 0), (w, h), 255),
        code @ 0x2591..=0x2593 => {
            let coverage = [64, 128, 191][(code - 0x2591) as usize];
            canvas.rect((0, 0), (w, h), coverage);
        }
        0x2594 => canvas.rect((0, 0), (w, (h + 4) / 8), 255),
        0x2595 => canvas.rect((w - eighths_across(1), 0), (w, h), 255),
        code @ 0x2596..=0x259f => {
            let [ul, ur, ll, lr] = QUADRANTS[(code - 0x2596) as usize];
            let quadrants = [
                (ul, (0, 0), (mx, my)),
                (ur, (mx, 0), (w, my)),
                (ll, (0, my), (mx, h)),
                (lr, (mx, my), (w, h)),
            ];
            for (on, from, to) in quadrants {
                if on {
                    canvas.rect(from, to, 255);
                }
            }
        }
        _ => return false,
    }
    true
}

/// The quadrants of U+2596–U+259F: upper left, upper right, lower left, lower right.
const QUADRANTS: [[bool; 4]; 10] = [
    [false, false, true, false],
    [false, false, false, true],
    [true, false, false, false],
    [true, false, true, true],
    [true, false, false, true],
    [true, true, true, false],
    [true, true, false, true],
    [false, true, false, false],
    [false, true, true, false],
    [false, true, true, true],
];
