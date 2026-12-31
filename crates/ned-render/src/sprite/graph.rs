// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Centre graph strokes like box lines so they meet across cells.
//! Line widths and branch curves follow Zed's git graph (2 px lines, 1.5 px strokes on rings, bends ⅓ row high).

use ned_display::{GRAPH_DOWN, GRAPH_STEM, GRAPH_TURN};

use super::canvas::{Canvas, centred, segment_distance};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Piece {
    Node,
    /// Current or marked state.
    Filled,
    Across,
    Down,
    Branch,
    LastBranch,
    Stem,
}

impl Piece {
    pub(crate) fn of(c: char) -> Option<Piece> {
        Some(match c {
            '○' => Piece::Node,
            '●' => Piece::Filled,
            '─' => Piece::Across,
            '│' => Piece::Down,
            '├' => Piece::Branch,
            '└' => Piece::LastBranch,
            _ => return None,
        })
    }

    /// The piece a graph's combining mark `c` adds to the cell of the character before it.
    pub(crate) fn of_mark(c: char) -> Option<Piece> {
        Some(match c {
            GRAPH_STEM => Piece::Stem,
            GRAPH_DOWN => Piece::Down,
            GRAPH_TURN => Piece::LastBranch,
            _ => return None,
        })
    }
}

const CURVE_STEPS: u16 = 16;

pub(super) fn draw_graph(canvas: &mut Canvas, piece: Piece, t: u32) -> bool {
    let g = Geometry::of(canvas, t);
    match piece {
        Piece::Node => {
            let ring = g.radius - g.stroke / 2.0;
            canvas.stroke(g.stroke, |x, y| (g.distance(x, y) - ring).abs());
        }
        Piece::Filled => canvas.fill_where(|x, y| g.distance(x, y) <= g.radius),
        Piece::Across => canvas.rect((0, g.row.0), (canvas.width(), g.row.1), 255),
        Piece::Down => canvas.rect((g.column.0, 0), (g.column.1, canvas.height()), 255),
        Piece::Stem => {
            // The stem starts half a light line inside the ring's outer edge so the two join
            // without a seam and an icon in the node's place keeps its own lower half.
            let top = (g.cy + g.radius - t as f32 / 2.0).floor() as u32;
            canvas.rect((g.column.0, top), (g.column.1, canvas.height()), 255);
        }
        Piece::Branch | Piece::LastBranch => {
            if piece == Piece::Branch {
                canvas.rect((g.column.0, 0), (g.column.1, canvas.height()), 255);
            }
            let (w, h) = (canvas.width() as f32, canvas.height() as f32);
            // The last stretch to the edge is straight so it meets the next cell's line on whole pixels.
            let start = (g.cx, g.cy - h / 3.0);
            let (corner, end) = ((g.cx, g.cy), (w - t as f32, g.cy));
            canvas.rect((end.0 as u32, g.row.0), (canvas.width(), g.row.1), 255);
            let curve: Vec<(f32, f32)> = (0..=CURVE_STEPS)
                .map(|i| quadratic(start, corner, end, f32::from(i) / f32::from(CURVE_STEPS)))
                .collect();
            canvas.stroke(g.line, |x, y| {
                let stem = segment_distance(x, y, (g.cx, 0.0), start);
                curve
                    .windows(2)
                    .map(|s| segment_distance(x, y, s[0], s[1]))
                    .fold(stem, f32::min)
            });
        }
    }
    true
}

struct Geometry {
    line: f32,
    /// The pixel columns and rows of the lines, `[first, end)`.
    column: (u32, u32),
    row: (u32, u32),
    cx: f32,
    cy: f32,
    radius: f32,
    stroke: f32,
}

impl Geometry {
    fn of(canvas: &Canvas, t: u32) -> Geometry {
        let line = 2 * t;
        let column = centred(canvas.width(), line);
        let row = centred(canvas.height(), line);
        let line_f = line as f32;
        Geometry {
            line: line_f,
            column,
            row,
            cx: column.0 as f32 + line_f / 2.0,
            cy: row.0 as f32 + line_f / 2.0,
            radius: (canvas.width() as f32 - t as f32) / 2.0,
            stroke: 1.5 * t as f32,
        }
    }

    fn distance(&self, x: f32, y: f32) -> f32 {
        ((x - self.cx).powi(2) + (y - self.cy).powi(2)).sqrt()
    }
}

fn quadratic(a: (f32, f32), b: (f32, f32), c: (f32, f32), s: f32) -> (f32, f32) {
    let r = 1.0 - s;
    let at = |a: f32, b: f32, c: f32| r * r * a + 2.0 * r * s * b + s * s * c;
    (at(a.0, b.0, c.0), at(a.1, b.1, c.1))
}
