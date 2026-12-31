// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Filled and hollow dots share an x-height box even when adjacent cell widths differ.

use ned_display::icon::SPINNER_STEPS;
use ned_display::{IconShape, IconSize};
use ned_platform::fonts::GlyphImage;

use super::canvas::{Canvas, segment_distance};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct IconSprite {
    pub shape: IconShape,
    pub frame: u8,
    pub size: u16,
    pub top: u16,
}

impl IconSprite {
    pub fn new(
        shape: IconShape,
        frame: usize,
        baseline: i32,
        (x_height, cap_height): (f32, f32),
    ) -> IconSprite {
        let (size, top) = match shape.size() {
            IconSize::XHeight => {
                let size = (x_height * 0.8).round().max(2.0);
                (size, (baseline as f32 - x_height / 2.0 - size / 2.0).round())
            }
            IconSize::CapHeight => {
                let size = cap_height.round().max(4.0);
                (size, baseline as f32 - size)
            }
            IconSize::Em => {
                let size = (cap_height * EM_PER_CAP).round().max(6.0);
                (size, (baseline as f32 - cap_height / 2.0 - size / 2.0).round())
            }
        };
        IconSprite {
            shape,
            frame: (frame % usize::from(SPINNER_STEPS)) as u8,
            size: size as u16,
            top: top.max(0.0) as u16,
        }
    }
}

/// An em in cap heights: the UI fonts' capitals are about 0.73 of it (Inter's, JetBrains Mono's).
const EM_PER_CAP: f32 = 1.37;

/// Match the available width's parity to centre on whole pixels.
fn centred_width(want: f32, room: u32) -> u32 {
    let mut w = (want.round() as u32).min(room).max(1);
    if (room - w) % 2 == 1 {
        w = w.saturating_sub(1).max(1);
    }
    w
}

pub(super) fn draw_icon(canvas: &mut Canvas, sprite: IconSprite) -> bool {
    let size = f32::from(sprite.size);
    let top = f32::from(sprite.top);
    let room = canvas.width();
    let stroke = (size / 12.0).round().max(1.0);
    match sprite.shape {
        IconShape::Dot | IconShape::Ring => {
            let (cx, cy) = (room as f32 / 2.0, top + size / 2.0);
            let radius = size.min(room as f32) / 2.0;
            let hole = if sprite.shape == IconShape::Ring {
                (radius - stroke).max(radius / 2.0)
            } else {
                0.0
            };
            canvas.fill_where(|x, y| {
                let distance_sq = (x - cx).powi(2) + (y - cy).powi(2);
                (hole * hole..=radius * radius).contains(&distance_sq)
            });
        }
        IconShape::Lock => draw_lock(canvas, size, top, stroke),
        IconShape::Warning => draw_warning(canvas, size, top, stroke),
        IconShape::Error | IconShape::Info => draw_badge(canvas, sprite.shape, size, top, stroke),
        IconShape::Spinner => draw_spinner(canvas, size, top, stroke, sprite.frame),
        IconShape::Folder
        | IconShape::FolderOpen
        | IconShape::File
        | IconShape::ChevronRight
        | IconShape::ChevronDown
        | IconShape::Check
        | IconShape::Close => draw_outline(canvas, sprite.shape, size, top),
        IconShape::Indicator => draw_indicator(canvas, size, top, false),
        IconShape::IndicatorRing => draw_indicator(canvas, size, top, true),
    }
    true
}

/// A chevron's side length as a fraction of the em.
const CHEVRON_SIZE: f32 = 0.85;

/// Maximum right shift as a fraction of icon size.
const ICON_SHIFT: f32 = 0.1;

/// Dot diameter in ems and ring thickness as a fraction of the diameter.
const INDICATOR: f32 = 0.6;
const INDICATOR_LINE: f32 = 1.0 / 6.0;

fn draw_indicator(canvas: &mut Canvas, size: f32, top: f32, ring: bool) {
    let d = (size * INDICATOR).round().max(3.0);
    let (cx, cy) = (canvas.width() as f32 / 2.0, top + size / 2.0);
    let r = d / 2.0;
    let hole = if ring {
        r - (d * INDICATOR_LINE).round().max(1.0)
    } else {
        0.0
    };
    canvas.fill_where(|x, y| {
        let distance_sq = (x - cx).powi(2) + (y - cy).powi(2);
        (hole * hole..=r * r).contains(&distance_sq)
    });
}

/// Points are (x, y, corner radius) in a 16-unit square.
struct IconPath {
    points: &'static [(f32, f32, f32)],
    closed: bool,
    filled: bool,
}

impl IconPath {
    const fn open(points: &'static [(f32, f32, f32)]) -> IconPath {
        IconPath {
            points,
            closed: false,
            filled: false,
        }
    }

    const fn closed(points: &'static [(f32, f32, f32)]) -> IconPath {
        IconPath {
            points,
            closed: true,
            filled: false,
        }
    }
}

/// These paths use the proportions of Zed's 16 px icons on a quarter-unit grid.
fn outline_paths(shape: IconShape) -> &'static [IconPath] {
    const FOLDER: &[IconPath] = &[IconPath::closed(&[
        (2.5, 3.5, 1.75),
        (7.0, 3.5, 1.0),
        (8.75, 5.25, 1.0),
        (13.5, 5.25, 1.75),
        (13.5, 12.5, 1.75),
        (2.5, 12.5, 1.75),
    ])];
    const FOLDER_OPEN: &[IconPath] = &[
        IconPath::open(&[
            (6.0, 12.5, 0.0),
            (2.0, 12.5, 2.0),
            (2.0, 3.0, 2.0),
            (6.0, 3.0, 0.75),
            (8.0, 5.0, 0.75),
            (13.0, 5.0, 2.0),
            (13.0, 7.5, 0.0),
        ]),
        IconPath {
            points: &[
                (5.5, 7.5, 0.5),
                (14.0, 7.5, 0.5),
                (14.0, 12.5, 1.0),
                (5.5, 12.5, 0.0),
            ],
            closed: true,
            filled: true,
        },
    ];
    const FILE: &[IconPath] = &[
        IconPath::closed(&[
            (3.5, 2.0, 1.0),
            (9.75, 2.0, 1.0),
            (12.5, 5.0, 1.0),
            (12.5, 14.0, 1.0),
            (3.5, 14.0, 1.0),
        ]),
        IconPath::open(&[(9.0, 2.0, 0.0), (9.0, 5.5, 1.25), (12.5, 5.5, 0.0)]),
    ];
    const CHEVRON_RIGHT: &[IconPath] = &[IconPath::open(&[
        (6.5, 4.25, 0.0),
        (10.25, 8.0, 0.0),
        (6.5, 11.75, 0.0),
    ])];
    const CHEVRON_DOWN: &[IconPath] = &[IconPath::open(&[
        (4.25, 6.5, 0.0),
        (8.0, 10.25, 0.0),
        (11.75, 6.5, 0.0),
    ])];
    const CHECK: &[IconPath] = &[IconPath::open(&[
        (4.5, 9.0, 0.0),
        (7.0, 10.75, 0.0),
        (11.25, 4.75, 0.0),
    ])];
    const CLOSE: &[IconPath] = &[
        IconPath::open(&[(4.75, 4.5, 0.0), (11.25, 11.5, 0.0)]),
        IconPath::open(&[(11.25, 4.5, 0.0), (4.75, 11.5, 0.0)]),
    ];
    match shape {
        IconShape::Folder => FOLDER,
        IconShape::FolderOpen => FOLDER_OPEN,
        IconShape::File => FILE,
        IconShape::ChevronRight => CHEVRON_RIGHT,
        IconShape::ChevronDown => CHEVRON_DOWN,
        IconShape::Check => CHECK,
        IconShape::Close => CLOSE,
        _ => &[],
    }
}

const CORNER_STEPS: u16 = 6;

/// Snap odd strokes to pixel centres and even strokes to pixel edges to keep lines crisp.
fn path_points(path: &IconPath, (left, top): (f32, f32), size: f32, stroke: f32) -> Vec<(f32, f32)> {
    let odd = stroke as u32 % 2 == 1;
    let snap = |v: f32| if odd { (v - 0.5).round() + 0.5 } else { v.round() };
    let unit = size / 16.0;
    let at: Vec<(f32, f32, f32)> = path
        .points
        .iter()
        .map(|&(x, y, r)| (snap(left + x * unit), snap(top + y * unit), r * unit))
        .collect();
    let n = at.len();
    let mut out = Vec::with_capacity(n * usize::from(CORNER_STEPS));
    for (i, &(x, y, r)) in at.iter().enumerate() {
        let ends = !path.closed && (i == 0 || i + 1 == n);
        if r <= 0.0 || ends {
            out.push((x, y));
            continue;
        }
        let (px, py, _) = at[(i + n - 1) % n];
        let (nx, ny, _) = at[(i + 1) % n];
        let towards = |(tx, ty): (f32, f32)| {
            let length = ((tx - x).powi(2) + (ty - y).powi(2)).sqrt().max(f32::EPSILON);
            let r = r.min(length / 2.0);
            (x + (tx - x) * r / length, y + (ty - y) * r / length)
        };
        let (a, b) = (towards((px, py)), towards((nx, ny)));
        for step in 0..=CORNER_STEPS {
            let t = f32::from(step) / f32::from(CORNER_STEPS);
            let u = 1.0 - t;
            out.push((
                u * u * a.0 + 2.0 * u * t * x + t * t * b.0,
                u * u * a.1 + 2.0 * u * t * y + t * t * b.1,
            ));
        }
    }
    if path.closed
        && let Some(&first) = out.first()
    {
        out.push(first);
    }
    out
}

/// The even-odd test expects the path to repeat its first point at the end.
fn inside(points: &[(f32, f32)], (x, y): (f32, f32)) -> bool {
    let mut odd = false;
    for pair in points.windows(2) {
        let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
        if (y0 > y) != (y1 > y) && x < x0 + (y - y0) * (x1 - x0) / (y1 - y0) {
            odd = !odd;
        }
    }
    odd
}

fn draw_outline(canvas: &mut Canvas, shape: IconShape, size: f32, top: f32) {
    let stroke = (size * 1.2 / 16.0).round().max(1.0);
    let room = canvas.width() as f32;
    // To leave a gap in the tree, chevrons are smaller and stay centred over the indent guides.
    // Folders and files shift right as space permits.
    let (square, shift) = match shape {
        IconShape::ChevronRight | IconShape::ChevronDown => (size * CHEVRON_SIZE, 0.0),
        IconShape::Folder | IconShape::FolderOpen | IconShape::File => {
            (size, ((room - size) / 2.0).clamp(0.0, size * ICON_SHIFT))
        }
        _ => (size, 0.0),
    };
    let (top, size) = (top + (size - square) / 2.0, square);
    let left = (room - size) / 2.0 + shift;
    let paths: Vec<(Vec<(f32, f32)>, bool)> = outline_paths(shape)
        .iter()
        .map(|path| (path_points(path, (left, top), size, stroke), path.filled))
        .collect();
    for (points, _) in paths.iter().filter(|(_, filled)| *filled) {
        canvas.fill_scaled(0.8, |x, y| inside(points, (x, y)));
    }
    canvas.stroke(stroke, |x, y| {
        paths
            .iter()
            .flat_map(|(points, _)| points.windows(2))
            .map(|pair| segment_distance(x, y, pair[0], pair[1]))
            .fold(f32::MAX, f32::min)
    });
}

/// Fill the body because a lock outline looks like an `8` at 10 px.
fn draw_lock(canvas: &mut Canvas, size: f32, top: f32, stroke: f32) {
    let room = canvas.width();
    let body_w = centred_width(size * 0.7, room) as f32;
    let left = (room as f32 - body_w) / 2.0;
    let right = left + body_w;
    let bottom = top + size;
    let body_top = bottom - (size * 0.58).round();
    let corner = (size * 0.1).max(1.0);
    let cx = room as f32 / 2.0;
    let key = (size >= 14.0).then_some((body_top + (bottom - body_top) * 0.45, stroke * 0.9));
    canvas.fill_where(|x, y| {
        let inside = (left..right).contains(&x) && (body_top..bottom).contains(&y);
        let dx = (left + corner - x).max(x - (right - corner)).max(0.0);
        let dy = (body_top + corner - y).max(y - (bottom - corner)).max(0.0);
        let rounded = dx * dx + dy * dy <= corner * corner;
        let hole = key.is_some_and(|(cy, r)| {
            (x - cx).powi(2) + (y - cy).powi(2) <= r * r
                || ((x - cx).abs() <= r * 0.5 && y >= cy && y <= cy + r * 2.2)
        });
        inside && rounded && !hole
    });
    let outer = centred_width(body_w * 0.66, room) as f32;
    let r = (outer - stroke) / 2.0;
    let arch_cy = top + stroke / 2.0 + r;
    let leg_bottom = body_top + 0.5;
    canvas.stroke(stroke, |x, y| {
        if y < arch_cy {
            ((x - cx).powi(2) + (y - arch_cy).powi(2)).sqrt() - r
        } else {
            let leg = if x < cx { cx - r } else { cx + r };
            segment_distance(x, y, (leg, arch_cy), (leg, leg_bottom))
        }
        .abs()
    });
}

fn draw_warning(canvas: &mut Canvas, size: f32, top: f32, stroke: f32) {
    let room = canvas.width();
    let w = centred_width(size * 1.1, room) as f32;
    // Limit height by width so narrow cells don't turn the triangle into a spike.
    let bottom = top + size;
    let size = size.min((w * 0.95).round());
    let top = bottom - size;
    let cx = room as f32 / 2.0;
    let half = w / 2.0;
    let bar = stroke.max(size / 9.0) / 2.0;
    let (bar_top, bar_bottom) = (top + size * 0.36, top + size * 0.68);
    let (dot_top, dot_bottom) = (top + size * 0.77, top + size * 0.88);
    canvas.fill_where(|x, y| {
        let along = (y - top) / size;
        let inside = (top..bottom).contains(&y) && (x - cx).abs() <= half * along;
        let mark = (x - cx).abs() <= bar
            && ((bar_top..bar_bottom).contains(&y) || (dot_top..dot_bottom).contains(&y));
        inside && !mark
    });
}

fn draw_badge(canvas: &mut Canvas, shape: IconShape, size: f32, top: f32, stroke: f32) {
    let room = canvas.width();
    let d = centred_width(size, room) as f32;
    let bottom = top + size;
    let (cx, cy) = (room as f32 / 2.0, bottom - d / 2.0);
    let r = d / 2.0;
    let half = stroke.max(d / 10.0) / 2.0;
    let arm = r * 0.45;
    let error = shape == IconShape::Error;
    canvas.fill_where(|x, y| {
        let (dx, dy) = (x - cx, y - cy);
        let disc = dx * dx + dy * dy <= r * r;
        let mark = if error {
            let along = |sx: f32| ((dx - sx * dy).abs() / (1.0 + sx * sx).sqrt() <= half) && dx.abs() <= arm;
            along(1.0) || along(-1.0)
        } else {
            let stem = dx.abs() <= half && (-r * 0.15..r * 0.55).contains(&dy);
            let dot = dx * dx + (dy + r * 0.45).powi(2) <= (half * 1.3).powi(2);
            stem || dot
        };
        disc && !mark
    });
}

/// One atlas entry per size. The vertex shader selects a cell of this six-column sheet.
pub(super) fn spinner_sheet(icon: IconSprite, w: u16, h: u16) -> Option<GlyphImage> {
    const COLS: u16 = 6;
    let rows = u16::from(SPINNER_STEPS).div_ceil(COLS);
    let mut sheet = Canvas::new(w.checked_mul(COLS)?, h.checked_mul(rows)?).into_glyph();
    for frame in 0..SPINNER_STEPS {
        let mut cell = Canvas::new(w, h);
        draw_icon(&mut cell, IconSprite { frame, ..icon });
        let x = usize::from(u16::from(frame) % COLS * w);
        let y = usize::from(u16::from(frame) / COLS * h);
        for (i, row) in cell.into_glyph().data.chunks_exact(usize::from(w)).enumerate() {
            let at = (y + i) * sheet.width as usize + x;
            sheet.data[at..at + row.len()].copy_from_slice(row);
        }
    }
    Some(sheet)
}

/// Antialias both ends so the arc turns smoothly even at small sizes.
fn draw_spinner(canvas: &mut Canvas, size: f32, top: f32, stroke: f32, frame: u8) {
    let room = canvas.width() as f32;
    let d = size.min(room) * 0.9;
    let r = (d - stroke) / 2.0;
    let (cx, cy) = (room / 2.0, top + size / 2.0);
    let angle = f32::from(frame) * std::f32::consts::TAU / f32::from(SPINNER_STEPS);
    let (sin, cos) = angle.sin_cos();
    canvas.stroke(stroke, |x, y| {
        let (dx, dy) = (x - cx, y - cy);
        let ring = ((dx * dx + dy * dy).sqrt() - r).abs();
        // In the arc's own coordinates the upper right quadrant is empty.
        let gap = (dx * cos + dy * sin).min(dx * sin - dy * cos);
        ring.max(stroke / 2.0 + gap)
    });
}
