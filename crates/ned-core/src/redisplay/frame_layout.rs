// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Frame geometry gives the rectangles of the current tab's windows, its side slots and the echo area.

use ned_base::{FrameId, ViewId};
use ned_display::{MetricsTable, RectPx, ViewGeom};
use smallvec::SmallVec;

use crate::editor::Editor;
use crate::option::{OptType, frame_opt};
use crate::registry::{RegisterError, Registrar};
use crate::view::frame::Frame;
use crate::view::window::{Axis, CellRect, WindowTree, split_areas};

/// The width of each fringe at scale 1; the echo area's text wraps between the same fringes.
pub(crate) const FRINGE_PX: f32 = 8.0;

crate::declare_options! {
    /// The width of the version-control bars in logical pixels: the git gutter's, the directories' and the
    /// lists', at a window's left edge before the line numbers. Scaled with the frame, at most half the
    /// fringe; a removal's wedge grows with it. Applies live.
    pub VC_BAR_WIDTH: u32 = "git.gutter_bar_width", default 2, scopes GLOBAL, flags PERSIST,
        type OptType::Int { min: 1, max: 4 }, example 3;
}

pub(crate) fn vc_bar_width(ed: &Editor, frame: FrameId) -> u8 {
    u8::try_from(frame_opt(ed, VC_BAR_WIDTH, frame)).unwrap_or(u8::MAX)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ViewPlace {
    /// Foldable section carried by this window, including during lazy session restore.
    pub(crate) section: Option<crate::view::side::SectionState>,
    pub(crate) view: ViewId,
    /// Row layout fills in the gutter width.
    pub(crate) geom: ViewGeom,
    /// Body rows (the mode line excluded).
    pub(crate) rows: u32,
    /// Body columns: gutter and text area.
    pub(crate) cols: u32,
    pub(crate) right_divider: u16,
    /// Narrow splits use this width to trigger truncation outside visual-line mode.
    /// Full-width windows, floats and prompts use `None`.
    pub(crate) partial_width: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FrameGeometry {
    pub(crate) views: Vec<ViewPlace>,
    /// The echo area, fringes included.
    pub(crate) echo: RectPx,
    pub(crate) fringe: u16,
    pub(crate) dividers: SmallVec<[RectPx; 4]>,
    pub(crate) mode_line: Option<RectPx>,
}

impl FrameGeometry {
    /// Extends only the ends of split lines on the outer grid edges. The lower edge already meets
    /// the mode line or echo area, and interior ends meet the neighbouring split or side slot.
    pub(crate) fn extend_dividers(&mut self, left: u32, right: u32, top: u32) {
        for line in &mut self.dividers {
            if line.w == 0 || line.h == 0 {
                continue;
            }
            if line.h == 1 {
                if line.right() == self.echo.right() {
                    line.w += right;
                }
                if line.x == 0 {
                    line.x = -coord(left);
                    line.w += left;
                }
            } else if line.y == 0 {
                line.y = -coord(top);
                line.h += top;
            }
        }
    }
}

pub(crate) fn fringe_of(frame: &Frame) -> u16 {
    u16::try_from((FRINGE_PX * frame.scale.max(0.25)).round() as u32).unwrap_or(8)
}

/// A vertical divider covers the last pixel of the window to its left. Frame padding and
/// spare pixels beyond the frame's last whole column are outside the window tree.
pub(crate) fn right_divider(area: CellRect, frame_cols: u32) -> u16 {
    u16::from(area.col + area.cols < frame_cols)
}

/// `area` uses the frame's cells. The returned body uses `text` cells, which can
/// differ for a scaled terminal.
pub(crate) fn body_of(
    area: CellRect,
    metrics: &MetricsTable,
    text: &MetricsTable,
    [left, right]: [u16; 2],
    mode_line: u32,
) -> (u32, u32) {
    let ch = u32::from(metrics.cell_h.max(1));
    let text_px = metrics
        .span(area.col, area.cols)
        .1
        .saturating_sub(u32::from(left) + u32::from(right));
    let body_px = area.rows.saturating_sub(mode_line) * ch;
    let text_h = u32::from(text.cell_h.max(1));
    (text.cols_in(text_px).max(1), (body_px / text_h).max(1))
}

pub fn echo_text_cols(frame: &Frame, metrics: &MetricsTable) -> u32 {
    let echo = frame.areas(metrics).echo;
    let width = metrics.span(echo.col, echo.cols).1;
    let fringe = u32::from(fringe_of(frame)).min(width / 2);
    metrics.cols_in(width - 2 * fringe).max(1)
}

pub(crate) fn layout(
    frame: &Frame,
    metrics: &MetricsTable,
    mode_line: &dyn Fn(ViewId) -> u32,
) -> FrameGeometry {
    let ch = u32::from(metrics.cell_h.max(1));
    let fringe = fringe_of(frame);
    let areas = frame.areas(metrics);
    let rect = |cells: CellRect| {
        let (x, w) = metrics.span(cells.col, cells.cols);
        RectPx {
            x: coord(x),
            y: px(cells.row, ch),
            w,
            h: cells.rows * ch,
        }
    };
    // Mode line padding and gap use rows given up by windows before spare pixels.
    // Only spare pixels shift the echo area down. Windows extend to the hairline.
    let mut echo = rect(areas.echo);
    let (bar, stretch) = match areas.mode_line {
        Some(cells) => {
            let given_up = cells.rows.saturating_sub(1) * ch;
            let frame_rows = areas.echo.row + areas.echo.rows;
            let room = given_up + frame.size_px.1.saturating_sub(frame_rows * ch);
            let padding = (2 * frame.mode_line_padding_px(metrics)).min(room);
            let taken = padding + frame.mode_line_gap_px(metrics).min(room - padding);
            echo.y = echo.y.saturating_add_unsigned(taken.saturating_sub(given_up));
            let h = ch + padding;
            let bar = RectPx {
                y: echo.y.saturating_sub_unsigned(h),
                h,
                ..rect(cells)
            };
            (Some(bar), (cells.row, given_up.max(taken) - padding))
        }
        None => (None, (0, 0)),
    };
    let mut geometry = FrameGeometry {
        views: Vec::new(),
        echo,
        fringe,
        dividers: SmallVec::new(),
        mode_line: bar,
    };
    let at = Placing {
        mode_line,
        metrics,
        fringe,
        frame_cols: areas.windows.cols,
        stretch,
    };
    let place_slot = |slot: Option<(ViewId, CellRect)>, geometry: &mut FrameGeometry| {
        if let Some((view, area)) = slot {
            if area.row > 0 {
                geometry.dividers.push(above(area, metrics));
            }
            place(&WindowTree::Leaf(view), area, &at, geometry);
        }
    };
    place_slot(areas.top, &mut geometry);
    if let Some(tab) = frame.tab() {
        if areas.windows.row > 0 {
            geometry.dividers.push(above(areas.windows, metrics));
        }
        place(&tab.root, areas.windows, &at, &mut geometry);
    }
    place_slot(areas.side, &mut geometry);
    geometry
}

/// A horizontal divider uses the last pixel row of the window above.
fn above(cells: CellRect, metrics: &MetricsTable) -> RectPx {
    let (x, w) = metrics.span(cells.col, cells.cols);
    RectPx {
        x: coord(x),
        y: px(cells.row, u32::from(metrics.cell_h.max(1))) - 1,
        w,
        h: 1,
    }
}

struct Placing<'a> {
    mode_line: &'a dyn Fn(ViewId) -> u32,
    metrics: &'a MetricsTable,
    fringe: u16,
    frame_cols: u32,
    /// Mode line start row and extra pixels to reach its hairline.
    stretch: (u32, u32),
}

impl Placing<'_> {
    fn rect(&self, cells: CellRect) -> RectPx {
        let ch = u32::from(self.metrics.cell_h.max(1));
        let (row, by) = self.stretch;
        let (x, w) = self.metrics.span(cells.col, cells.cols);
        RectPx {
            x: coord(x),
            y: px(cells.row, ch),
            w,
            h: cells.rows * ch + if cells.row + cells.rows == row { by } else { 0 },
        }
    }
}

fn place(tree: &WindowTree, area: CellRect, at: &Placing<'_>, out: &mut FrameGeometry) {
    let (metrics, fringe) = (at.metrics, at.fringe);
    match tree {
        WindowTree::Leaf(view) => {
            let rect = at.rect(area);
            let (cols, rows) = body_of(area, metrics, metrics, [fringe; 2], (at.mode_line)(*view));
            out.views.push(ViewPlace {
                section: None,
                view: *view,
                geom: ViewGeom {
                    rect,
                    fringe_w: [fringe, fringe],
                    margin_w: [0, 0],
                    gutter_w: 0,
                    cell_w: metrics.cell_w,
                    advance: Some(metrics.grid()),
                    cell_h: metrics.cell_h,
                    text_scale: None,
                    scaled_header: false,
                },
                rows,
                cols,
                right_divider: right_divider(area, at.frame_cols),
                partial_width: (area.cols < at.frame_cols).then_some(area.cols),
            });
        }
        WindowTree::Split { axis, children } => {
            // The window model's division, so the cells drawn are the cells its operations measure.
            let areas = split_areas(*axis, children, area);
            for (i, ((child, _), cells)) in children.iter().zip(areas).enumerate() {
                if i > 0 && *axis == Axis::Horizontal {
                    out.dividers.push(RectPx {
                        x: coord(metrics.col_x(cells.col)) - 1,
                        w: 1,
                        ..at.rect(cells)
                    });
                } else if i > 0 {
                    out.dividers.push(above(cells, metrics));
                }
                place(child, cells, at, out);
            }
        }
    }
}

fn coord(x: u32) -> i32 {
    i32::try_from(x).unwrap_or(i32::MAX)
}

fn px(n: u32, size: u32) -> i32 {
    coord(n.saturating_mul(size))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
