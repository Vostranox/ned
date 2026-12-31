// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Place floats in z order so a float can anchor to an earlier one.

use std::sync::Arc;

use ned_base::ViewId;
use ned_display::{Advance, MetricsTable, RectPx, ViewGeom, ViewSnap};

use super::frame_layout::ViewPlace;
use crate::registry::{RegisterError, Registrar};
use crate::view::float::{self, Float, FloatAnchor, Z_TOASTS};
use crate::view::frame::Frame;
use crate::view::window::CellRect;

/// Hide toasts while they could cover a question. Gaps can move floats off the cell grid.
pub(crate) fn places(
    frame: &Frame,
    views: &[Arc<ViewSnap>],
    prompt: Option<&Arc<ViewSnap>>,
    metrics: &MetricsTable,
) -> Vec<(Float, ViewPlace)> {
    let (cw, ch) = (metrics.grid(), u32::from(metrics.cell_h.max(1)));
    let cells = frame.cells(metrics);
    // The prompt's card may come later in z order, so find it in advance.
    let card = frame
        .echo
        .host
        .and_then(|host| Some((host.prompt, card_cells(frame, host.float, cells, cw, ch)?)));
    let mut stacked = 0;
    let mut placed: Vec<Placed> = Vec::with_capacity(frame.floats.len());
    // A float with no room (`float::place`) and the floats placed against it stay hidden.
    let mut hidden: Vec<ViewId> = Vec::new();
    frame
        .floats
        .iter()
        .filter(|f| f.z < Z_TOASTS || !frame.echo.asks)
        .filter_map(|f| {
            if f.origin.is_some_and(|o| hidden.contains(&o)) {
                hidden.push(f.view);
                return None;
            }
            let f = &scaled(frame, f);
            let at = f.origin.and_then(|o| match card {
                Some((hosted, card)) if hosted == o => {
                    let prompt = prompt.filter(|p| p.id == hosted);
                    Some(hosted_cells(f.anchor, card, prompt, cw, ch))
                }
                _ => {
                    let rects: Vec<(ViewId, CellRect)> = placed.iter().map(|p| (p.view, p.rect)).collect();
                    origin_cells(f.anchor, o, views, prompt, &rects, cw, ch)
                }
            });
            let beside = placed
                .iter()
                .find(|p| f.anchor == FloatAnchor::Beside && Some(p.view) == f.origin);
            let mut p = locate(f, cells, at, beside, stacked, (cw, ch));
            if p.rect.rows == 0 {
                hidden.push(f.view);
                return None;
            }
            // Align with the input past the fringe. Mode line padding can shift the echo
            // area below its cell boundary, so its floats need the same offset.
            if let Some(line) = prompt.filter(|line| f.origin == Some(line.id)) {
                p.nudge.0 = p.nudge.0.saturating_add(to_i32(line.geom.text_x()));
                if card.is_none() {
                    let off_grid = line.geom.rect.y.rem_euclid(to_i32(ch));
                    p.nudge.1 = p.nudge.1.saturating_add(off_grid);
                }
            }
            if f.z >= Z_TOASTS {
                stacked += p.rect.rows + 1 + 2 * padding(f, cw, ch).1;
            }
            let place = view_place(&p, metrics);
            placed.push(p);
            Some((*f, place))
        })
        .collect()
}

/// Frame-anchored cards can be placed before building the prompt they host.
pub(crate) fn alone_place(frame: &Frame, view: ViewId, metrics: &MetricsTable) -> Option<ViewPlace> {
    let (cw, ch) = (metrics.grid(), u32::from(metrics.cell_h.max(1)));
    let p = alone(frame, view, frame.cells(metrics), cw, ch)?;
    Some(view_place(&p, metrics))
}

fn alone(frame: &Frame, view: ViewId, cells: (u32, u32), cw: Advance, ch: u32) -> Option<Placed> {
    let f = frame.floats.iter().find(|f| {
        f.view == view
            && f.z < Z_TOASTS
            && matches!(
                f.anchor,
                FloatAnchor::Frame | FloatAnchor::Top | FloatAnchor::Bottom
            )
    })?;
    Some(locate(&scaled(frame, f), cells, None, None, 0, (cw, ch)))
}

fn card_cells(frame: &Frame, card: ViewId, cells: (u32, u32), cw: Advance, ch: u32) -> Option<CellRect> {
    let p = alone(frame, card, cells, cw, ch)?;
    let ext = (cw.cols_over(p.ext), p.ext.div_ceil(ch));
    Some(CellRect {
        col: p.rect.col.saturating_sub(ext.0),
        row: p.rect.row.saturating_sub(ext.1),
        cols: p.rect.cols + 2 * ext.0,
        rows: p.rect.rows + 2 * ext.1,
    })
}

/// Use the whole card to keep completions clear of its border, but align them
/// horizontally with the prompt cursor.
fn hosted_cells(
    anchor: FloatAnchor,
    card: CellRect,
    prompt: Option<&Arc<ViewSnap>>,
    cw: Advance,
    ch: u32,
) -> CellRect {
    let cursor = prompt
        .filter(|_| anchor == FloatAnchor::Cursor)
        .and_then(|p| anchor_cells(FloatAnchor::Cursor, p, cw, ch));
    match cursor {
        Some(cursor) => CellRect {
            col: cursor.col,
            cols: 1,
            ..card
        },
        None => card,
    }
}

fn scaled(frame: &Frame, f: &Float) -> Float {
    Float {
        look: f.look.scaled(frame.scale),
        ..*f
    }
}

fn padding(f: &Float, cw: Advance, ch: u32) -> (u32, u32) {
    let px = u32::from(f.look.padding_px);
    (cw.cols_over(px), px.div_ceil(ch))
}

fn locate(
    f: &Float,
    cells: (u32, u32),
    at: Option<CellRect>,
    beside: Option<&Placed>,
    stacked: u32,
    cell: (Advance, u32),
) -> Placed {
    let (cw, ch) = cell;
    let pad = padding(f, cw, ch);
    let gapped = f.look.gap_px > 0 && matches!(f.anchor, FloatAnchor::Cursor | FloatAnchor::Beside);
    let ext = frame_px(f);
    // Count both edges of this float and only the facing edge of its neighbour.
    let away = 2 * ext + u32::from(f.look.gap_px) + beside.map_or(0, |o| o.ext);
    let room = if gapped {
        (cw.cols_over(away), away.div_ceil(ch))
    } else {
        (0, 0)
    };
    let rect = float::place(f, cells, at, stacked, room);
    let rect = if gapped {
        CellRect {
            col: within_padding(rect, pad, cells).col,
            ..rect
        }
    } else {
        within_padding(rect, pad, cells)
    };
    let nudge = match (gapped, f.anchor, at) {
        (true, FloatAnchor::Cursor, Some(cursor)) => {
            let by = to_i32(ext + u32::from(f.look.gap_px));
            (0, if rect.row > cursor.row { by } else { -by })
        }
        (true, FloatAnchor::Beside, _) => beside.map_or((0, 0), |o| {
            let by = to_i32(o.ext + u32::from(f.look.gap_px) + ext);
            // Align the outer edges even when the two borders differ in size.
            let level = (
                o.nudge.0 - to_i32(o.ext) + to_i32(ext),
                o.nudge.1 - to_i32(o.ext) + to_i32(ext),
            );
            if rect.row >= o.rect.row + o.rect.rows {
                (level.0, o.nudge.1 + by)
            } else if rect.row + rect.rows <= o.rect.row {
                (level.0, o.nudge.1 - by)
            } else if rect.col >= o.rect.col + o.rect.cols {
                (o.nudge.0 + by, level.1)
            } else {
                (o.nudge.0 - by, level.1)
            }
        }),
        // Match the off-grid offset inherited from the echo line.
        (false, FloatAnchor::Beside, _) => (0, beside.map_or(0, |o| o.nudge.1)),
        _ => (0, 0),
    };
    Placed {
        view: f.view,
        rect,
        nudge,
        ext,
    }
}

fn view_place(p: &Placed, metrics: &MetricsTable) -> ViewPlace {
    let ch = u32::from(metrics.cell_h.max(1));
    let (x, w) = metrics.span(p.rect.col, p.rect.cols);
    ViewPlace {
        view: p.view,
        section: None,
        geom: ViewGeom {
            rect: RectPx {
                x: to_i32(x).saturating_add(p.nudge.0),
                y: to_i32(p.rect.row * ch).saturating_add(p.nudge.1),
                w,
                h: p.rect.rows * ch,
            },
            fringe_w: [0, 0],
            margin_w: [0, 0],
            gutter_w: 0,
            cell_w: metrics.cell_w,
            advance: Some(metrics.grid()),
            cell_h: metrics.cell_h,
            text_scale: None,
            scaled_header: false,
        },
        rows: p.rect.rows,
        cols: p.rect.cols,
        right_divider: 0,
        partial_width: None,
    }
}

struct Placed {
    view: ViewId,
    rect: CellRect,
    /// Pixel offset from the cell grid.
    nudge: (i32, i32),
    /// Border and padding in pixels on each side.
    ext: u32,
}

fn frame_px(f: &Float) -> u32 {
    let border = if f.border.is_some() {
        u32::from(super::FLOAT_BORDER_PX)
    } else {
        0
    };
    border + u32::from(f.look.padding_px)
}

fn to_i32(px: u32) -> i32 {
    i32::try_from(px).unwrap_or(i32::MAX)
}

fn within_padding(rect: CellRect, pad: (u32, u32), cells: (u32, u32)) -> CellRect {
    let fit = |at: u32, len: u32, pad: u32, total: u32| {
        let last = total.saturating_sub(len + pad);
        if last < pad { at } else { at.clamp(pad, last) }
    };
    CellRect {
        col: fit(rect.col, rect.cols, pad.0, cells.0),
        row: fit(rect.row, rect.rows, pad.1, cells.1),
        ..rect
    }
}

/// Use the whole echo line as the cursor cell so completions appear above a bottom prompt.
fn origin_cells(
    anchor: FloatAnchor,
    origin: ViewId,
    views: &[Arc<ViewSnap>],
    prompt: Option<&Arc<ViewSnap>>,
    placed: &[(ViewId, CellRect)],
    cw: Advance,
    ch: u32,
) -> Option<CellRect> {
    if let Some(v) = views.iter().find(|v| v.id == origin) {
        return anchor_cells(anchor, v, cw, ch);
    }
    if let Some(p) = prompt.filter(|p| p.id == origin) {
        return anchor_cells(FloatAnchor::View, p, cw, ch);
    }
    placed
        .iter()
        .find(|(view, _)| *view == origin)
        .map(|(_, rect)| *rect)
}

fn anchor_cells(anchor: FloatAnchor, v: &ViewSnap, cw: Advance, ch: u32) -> Option<CellRect> {
    let left = u32::try_from(v.geom.rect.x).ok()?;
    let x = cw.col_at(left);
    let y = u32::try_from(v.geom.rect.y).ok()? / ch;
    match anchor {
        FloatAnchor::Cursor => {
            let rect = super::cursor_rect(v)?;
            let top = u32::try_from(rect.y.max(0)).ok()?;
            let bottom = top.saturating_add(rect.h.max(1));
            Some(CellRect {
                col: cw.col_at(u32::try_from(rect.x.max(0)).ok()?),
                row: top / ch,
                cols: 1,
                rows: bottom.div_ceil(ch) - top / ch,
            })
        }
        FloatAnchor::View | FloatAnchor::Beside | FloatAnchor::Below => Some(CellRect {
            col: x,
            row: y,
            cols: cw.col_at(left + v.geom.rect.w) - x,
            rows: v.geom.rect.h / ch,
        }),
        FloatAnchor::Frame | FloatAnchor::Top | FloatAnchor::Bottom => None,
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
