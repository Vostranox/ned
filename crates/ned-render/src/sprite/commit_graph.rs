// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Commit lanes span two cells, so the ring radius is half a cell.
//! Ring thickness follows Zed's commit graph (1.5 px stroke for a 4.5 px radius).

use ned_display::GraphCell;

use super::canvas::{Canvas, segment_distance};

pub(super) fn draw_graph(canvas: &mut Canvas, cell: GraphCell, t: u32) -> bool {
    if cell.is_empty() {
        return false;
    }
    let (w, h) = (canvas.width() as f32, canvas.height() as f32);
    let width = (2 * t) as f32;
    let centre = (on_grid(canvas.width(), 2 * t), on_grid(canvas.height(), 2 * t));
    let radius = centre.0.min(w - centre.0);
    let ring = (radius / 3.0).max(1.0);
    let node = cell.contains(GraphCell::NODE);
    // Stop each arm at the ring to leave its centre hollow.
    let start = move |end: (f32, f32)| {
        if !node {
            return centre;
        }
        let (dx, dy) = (end.0 - centre.0, end.1 - centre.1);
        let length = (dx * dx + dy * dy).sqrt().max(f32::EPSILON);
        (centre.0 + dx * radius / length, centre.1 + dy * radius / length)
    };
    let ends = [
        (GraphCell::UP, (centre.0, 0.0)),
        (GraphCell::DOWN, (centre.0, h)),
        (GraphCell::LEFT, (0.0, centre.1)),
        (GraphCell::RIGHT, (w, centre.1)),
        (GraphCell::UP_LEFT, (0.0, 0.0)),
        (GraphCell::UP_RIGHT, (w, 0.0)),
        (GraphCell::DOWN_LEFT, (0.0, h)),
        (GraphCell::DOWN_RIGHT, (w, h)),
    ];
    let arms: Vec<((f32, f32), (f32, f32))> = ends
        .into_iter()
        .filter(|&(arm, _)| cell.contains(arm))
        .map(|(_, end)| (start(end), end))
        .collect();
    let bottom = cell.contains(GraphCell::BOTTOM);
    let edge = h - width / 2.0;
    canvas.stroke(width, |x, y| {
        let arm = arms
            .iter()
            .map(|&(a, b)| segment_distance(x, y, a, b))
            .fold(f32::INFINITY, f32::min);
        if bottom {
            arm.min(segment_distance(x, y, (0.0, edge), (w, edge)))
        } else {
            arm
        }
    });
    if node {
        let middle = radius - ring / 2.0;
        canvas.stroke(ring, |x, y| {
            (((x - centre.0).powi(2) + (y - centre.1).powi(2)).sqrt() - middle).abs()
        });
    }
    true
}

/// For whole-pixel coverage, centre even widths on pixel edges and odd widths on pixel centres.
fn on_grid(size: u32, width: u32) -> f32 {
    let half = (size / 2) as f32;
    if width.is_multiple_of(2) { half } else { half + 0.5 }
}
