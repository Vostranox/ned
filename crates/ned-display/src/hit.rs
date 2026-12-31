// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Hit testing on the *shown* frame. The UI resolves a pointer to a [`Hit`] and sends it with the event.
//! The core maps the shown position through later edits, testing the pixel again only if the log expired.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, DecorId, Pos, SessionId, Version, ViewId};
use ned_text::FringeSide;

use crate::frame::FrameSnap;
use crate::row::{DisplayRow, RowKind};
use crate::view::{ViewContent, ViewGeom, ViewSnap};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HitTarget {
    /// The buffer position of the element under the pointer, never rounded to the nearest boundary.
    Pos(Pos),
    Virtual {
        decor: DecorId,
        /// The row within the anchor line's block.
        idx: u32,
        anchor: Pos,
        /// The cell of its row under the pointer, from the text area's left edge (a cursor row's column).
        col: u16,
    },
    Gutter {
        /// The 0-based buffer line.
        line: u32,
    },
    Fringe {
        /// The 0-based buffer line.
        line: u32,
        side: FringeSide,
    },
    Cell {
        col: u16,
        /// Pixel offset from the grid origin in the program's whole-cell coordinates.
        px: (u32, u32),
        /// Whole cell dimensions in the view that supplied `px`. Another view
        /// of this terminal may determine the program's pixel dimensions.
        cell: (u16, u16),
    },
    Agent(SessionId),
    Segment(u16),
    #[default]
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HitArea {
    /// A view's text body (fringes, gutter and margins included).
    Body,
    Header,
    ModeLine,
    /// `row` is the screen row.
    Terminal,
    Float,
    Echo,
    ColDivider,
    RowDivider,
}

pub const DIVIDER_GRAB_PX: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hit {
    pub view: Option<ViewId>,
    /// The float's z order.
    pub float: Option<u16>,
    pub area: HitArea,
    /// The row index inside its area.
    pub row: u32,
    pub target: HitTarget,
    /// For the frame mode line, use the buffer of the window it shows.
    pub buffer: Option<BufferId>,
    /// The buffer version the shown text view was built from, or [`Version::ZERO`] outside a text view.
    pub version: Version,
    /// On text inserted by a decoration, distinct from the character at the same position.
    pub inline: bool,
    /// Past the last element (including the right fringe) or below the last row.
    /// The target still comes from [`crate::RowMap::end`] if set.
    pub void: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PointerShape {
    #[default]
    Arrow,
    Text,
    Hand,
    ColResize,
    RowResize,
}

/// A list item's mouse range defaults to its first line.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HoverSpan {
    pub view: ViewId,
    pub range: Range<Pos>,
}

/// Recompute when the hit or hover span changes so the hand tracks the highlight.
pub fn pointer_shape(hit: Option<&Hit>, hover: Option<&HoverSpan>) -> PointerShape {
    let Some(hit) = hit else {
        return PointerShape::Arrow;
    };
    match (hit.area, hit.target) {
        (HitArea::Body, _) if hit.void => PointerShape::Arrow,
        (HitArea::Body, HitTarget::Pos(p))
            if hover.is_some_and(|h| hit.view == Some(h.view) && h.range.contains(&p)) =>
        {
            PointerShape::Hand
        }
        (HitArea::Body, HitTarget::Pos(_) | HitTarget::Virtual { .. })
        | (HitArea::Terminal | HitArea::Echo, _) => PointerShape::Text,
        (HitArea::Header, HitTarget::Segment(_)) => PointerShape::Hand,
        (HitArea::ColDivider, _) => PointerShape::ColResize,
        (HitArea::RowDivider, _) => PointerShape::RowResize,
        _ => PointerShape::Arrow,
    }
}

pub fn hit_test(f: &FrameSnap, x: f32, y: f32) -> Option<Hit> {
    if !(x.is_finite() && y.is_finite()) {
        return None;
    }
    let (px, py) = (x.floor() as i32, y.floor() as i32);
    // Floats are in drawing order. A hosted prompt is drawn after the last float at its host's z.
    let top = f.floats.iter().rev().find(|float| float.rect.contains(px, py));
    if let Some((prompt, over)) = f.echo.hosted_prompt()
        && top.is_none_or(|float| float.z <= over)
        && prompt.geom.rect.contains(px, py)
    {
        return view_hit(prompt, px, py);
    }
    if let Some(float) = top {
        let content = float.content_box();
        let (row, target) = rows_hit(&float.rows, content.y, py, px - content.x);
        return Some(Hit {
            view: float.view,
            float: Some(float.z),
            area: HitArea::Float,
            row,
            target,
            buffer: float.source.map(|(buffer, _)| buffer),
            version: float.source.map_or(Version::ZERO, |(_, version)| version),
            inline: false,
            void: false,
        });
    }
    if f.echo.rect.contains(px, py) {
        if let Some(prompt) = f.echo.own_prompt() {
            return view_hit(prompt, px, py);
        }
        let (row, target) = rows_hit(&f.echo.rows, f.echo.rect.y, py, px - f.echo.rect.x);
        return Some(Hit {
            view: None,
            float: None,
            area: HitArea::Echo,
            row,
            target,
            buffer: None,
            version: Version::ZERO,
            inline: false,
            void: false,
        });
    }
    // Record the shown buffer so queued input cannot reach its replacement.
    if let Some(bar) = f.mode_line.as_ref().filter(|bar| bar.rect.contains(px, py)) {
        return Some(Hit {
            view: Some(bar.view),
            float: None,
            area: HitArea::ModeLine,
            row: 0,
            target: bar.row.map.target_at(offset(px, bar.rect.x)),
            buffer: f.views.iter().find(|v| v.id == bar.view).map(|v| shown_buffer(v)),
            version: Version::ZERO,
            inline: false,
            void: false,
        });
    }
    if let Some(area) = divider_at(f, px, py) {
        return Some(Hit {
            view: None,
            float: None,
            area,
            row: 0,
            target: HitTarget::None,
            buffer: None,
            version: Version::ZERO,
            inline: false,
            void: false,
        });
    }
    f.views.iter().find_map(|view| view_hit(view, px, py))
}

fn divider_at(f: &FrameSnap, px: i32, py: i32) -> Option<HitArea> {
    let near = |p: i32, line: i32| p.abs_diff(line) <= DIVIDER_GRAB_PX as u32;
    let along = |p: i32, from: i32, len: u32| (from..from.saturating_add_unsigned(len)).contains(&p);
    let column = f
        .dividers
        .iter()
        .any(|d| d.h > d.w && near(px, d.x) && along(py, d.y, d.h));
    if column {
        return Some(HitArea::ColDivider);
    }
    f.dividers
        .iter()
        .any(|d| d.h <= d.w && near(py, d.y) && along(px, d.x, d.w))
        .then_some(HitArea::RowDivider)
}

fn shown_buffer(view: &ViewSnap) -> BufferId {
    match &view.content {
        ViewContent::Text(text) => text.buffer,
        ViewContent::Terminal(term) => term.buffer,
    }
}

fn view_hit(view: &ViewSnap, px: i32, py: i32) -> Option<Hit> {
    let geom = &view.geom;
    if !geom.rect.contains(px, py) {
        return None;
    }
    let buffer = Some(shown_buffer(view));
    let version = match &view.content {
        ViewContent::Text(text) => text.version,
        ViewContent::Terminal(_) => Version::ZERO,
    };
    let hit = |area, row, target| Hit {
        view: Some(view.id),
        float: None,
        area,
        row,
        target,
        buffer,
        version,
        inline: false,
        void: false,
    };
    let mut body = geom.rect;
    if let Some(mode_line) = &view.mode_line {
        if py >= geom.rect.bottom() - i32::from(mode_line.height) {
            let target = mode_line.map.target_at(offset(px, geom.rect.x));
            return Some(hit(HitArea::ModeLine, 0, target));
        }
        body.h = body.h.saturating_sub(u32::from(mode_line.height));
    }
    if let Some(header) = &view.header {
        if py < geom.rect.y + i32::from(header.height) {
            let target = header.map.target_at(offset(px, geom.rect.x));
            return Some(hit(HitArea::Header, 0, target));
        }
        body.y += i32::from(header.height);
        body.h = body.h.saturating_sub(u32::from(header.height));
    }
    match &view.content {
        ViewContent::Text(text) => Some(body_hit(
            hit(HitArea::Body, 0, HitTarget::None),
            geom,
            &text.rows,
            body.y + text.top_px,
            px,
            py,
        )),
        ViewContent::Terminal(term) => {
            // The grid starts where a text view's text does (the renderer's placement).
            let left = geom
                .rect
                .x
                .saturating_add(i32::try_from(geom.text_x()).unwrap_or(i32::MAX));
            let (x, y) = (offset(px, left), offset(py, body.y));
            let last = |n: u16| u32::from(n.saturating_sub(1));
            let cell_h = u32::from(geom.cell_h.max(1));
            let row = (y / cell_h).min(last(term.rows));
            let grid = geom.grid();
            let col = grid.col_at(x).min(last(term.cols));
            // Preserve the offset within the cell when converting to the program's whole-cell grid.
            let cell_w = u32::from(geom.cell_w.max(1));
            let inside = x.saturating_sub(grid.col_x(col)).min(cell_w - 1);
            let target = HitTarget::Cell {
                col: u16::try_from(col).unwrap_or(u16::MAX),
                px: (col * cell_w + inside, y.min((row + 1) * cell_h - 1)),
                cell: (geom.cell_w.max(1), geom.cell_h.max(1)),
            };
            Some(hit(HitArea::Terminal, row, target))
        }
    }
}

fn body_hit(mut hit: Hit, geom: &ViewGeom, rows: &[Arc<DisplayRow>], top: i32, px: i32, py: i32) -> Hit {
    let x = offset(px, geom.rect.x);
    let [margin_l, margin_r] = geom.margin_w.map(u32::from);
    let [fringe_l, fringe_r] = geom.fringe_w.map(u32::from);
    let right_fringe = geom.rect.w.saturating_sub(margin_r + fringe_r);
    let Some((index, row)) = row_at(rows, top, py) else {
        hit.target = rows.last().map_or(HitTarget::None, |row| row.map.end_target());
        hit.row = u32::try_from(rows.len()).unwrap_or(u32::MAX);
        hit.void = true;
        return hit;
    };
    hit.row = index;
    let line = match row.kind {
        RowKind::Text { line, .. } => Some(line),
        _ => None,
    };
    hit.target = if x < margin_l || x >= right_fringe + fringe_r {
        HitTarget::None
    } else if x < margin_l + fringe_l {
        line.map_or(HitTarget::None, |line| HitTarget::Fringe {
            line,
            side: FringeSide::Left,
        })
    } else if x < geom.text_x() {
        line.map_or(HitTarget::None, |line| HitTarget::Gutter { line })
    } else if x >= right_fringe {
        // The right fringe hits the same position as empty space past the last stop.
        hit.void = true;
        row.map.end_target()
    } else {
        let x = x - geom.text_x();
        hit.void = row.map.past_end(x);
        let (target, inline) = row.map.hit_at(x);
        hit.inline = inline;
        target
    };
    hit
}

fn rows_hit(rows: &[Arc<DisplayRow>], top: i32, py: i32, x: i32) -> (u32, HitTarget) {
    match row_at(rows, top, py) {
        Some((index, row)) => (index, row.map.target_at(u32::try_from(x).unwrap_or(0))),
        None => (u32::try_from(rows.len()).unwrap_or(u32::MAX), HitTarget::None),
    }
}

fn row_at(rows: &[Arc<DisplayRow>], top: i32, py: i32) -> Option<(u32, &DisplayRow)> {
    let mut y = top;
    for (i, row) in rows.iter().enumerate() {
        y += i32::from(row.height);
        if py < y {
            return Some((u32::try_from(i).unwrap_or(u32::MAX), row));
        }
    }
    None
}

fn offset(p: i32, origin: i32) -> u32 {
    u32::try_from(p - origin).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{EchoSnap, ImeRequest};
    use crate::row::MapStop;
    use crate::style::Rgba;
    use crate::view::{RectPx, TextView};
    use ned_base::BufferId;
    use smallvec::SmallVec;

    fn frame() -> FrameSnap {
        let geom = ViewGeom {
            rect: RectPx {
                x: 0,
                y: 0,
                w: 512,
                h: 80,
            },
            fringe_w: [8, 8],
            margin_w: [0, 0],
            gutter_w: 32,
            cell_w: 8,
            advance: None,
            cell_h: 20,
            text_scale: None,
            scaled_header: false,
        };
        let view = ViewSnap {
            id: ViewId::default(),
            geom,
            selected: true,
            content: ViewContent::Text(TextView {
                buffer: BufferId::default(),
                version: Version(7),
                rows: Vec::new(),
                top_px: 0,
                cursors: SmallVec::new(),
                images: Vec::new(),
            }),
            header: None,
            mode_line: Some(Arc::new(DisplayRow::new(RowKind::ModeLine, 20, 15).sealed())),
        };
        FrameSnap {
            id: ned_base::FrameId::default(),
            size_px: (512, 100),
            clear: Rgba::rgb(0x18, 0x18, 0x18),
            title: "t".into(),
            views: vec![Arc::new(view)],
            dividers: SmallVec::new(),
            echo: Arc::new(EchoSnap {
                rect: RectPx {
                    x: 0,
                    y: 80,
                    w: 512,
                    h: 20,
                },
                rows: Vec::new(),
                prompt: None,
                over: None,
            }),
            floats: Vec::new(),
            ime: ImeRequest::default(),
            divider: crate::style::StyleId::DEFAULT,
            vc_bar_width: 2,
            minimize: 0,
            raise: 0,
            activation: None,
            window: crate::frame::WindowSpec::default(),
            spinner: None,
            metrics_epoch: 0,
            mode_line: None,
        }
    }

    #[test]
    fn the_frames_mode_line_is_its_windows() {
        let mut f = frame();
        let view = ViewId::from(slotmap::KeyData::from_ffi(7));
        let mut row = DisplayRow::new(RowKind::ModeLine, 20, 15);
        row.map.stops = Box::new([MapStop {
            x: 16,
            w: 32,
            cells: 4,
            bytes: 0,
            target: HitTarget::Segment(2),
        }]);
        let rect = RectPx {
            x: 0,
            y: 60,
            w: 512,
            h: 20,
        };
        f.mode_line = Some(crate::frame::FrameModeLine {
            view,
            rect,
            row: Arc::new(row.sealed()),
            hairline: RectPx { h: 1, ..rect },
            hairline_style: crate::StyleId::DEFAULT,
        });
        let hit = hit_test(&f, 20.0, 70.0).unwrap();
        assert_eq!(
            (hit.view, hit.area, hit.target),
            (Some(view), HitArea::ModeLine, HitTarget::Segment(2))
        );
        assert_eq!(hit_test(&f, 100.0, 70.0).unwrap().target, HitTarget::None);
        assert_eq!(hit_test(&f, 100.0, 90.0).unwrap().area, HitArea::Echo);
        assert_eq!(hit.buffer, None, "a window the frame does not show");
        let shown = f.views[0].id;
        f.mode_line.as_mut().expect("the bar").view = shown;
        let ViewContent::Text(text) = &f.views[0].content else {
            unreachable!()
        };
        let buffer = text.buffer;
        assert_eq!(hit_test(&f, 20.0, 70.0).unwrap().buffer, Some(buffer));
    }

    struct Blank;

    impl crate::term::TermSource for Blank {
        fn extract(&self, _: &mut crate::term::TermRows, _: bool) -> crate::term::Extracted {
            crate::term::Extracted::Same
        }
        fn send_key(&self, _: &crate::input::KeyInput) -> bool {
            false
        }
        fn send_text(&self, _: &str) {}
    }

    #[test]
    fn a_terminal_cell_is_counted_from_its_grid_below_the_header() {
        let mut f = frame();
        let mut view = (*f.views[0]).clone();
        view.content = ViewContent::Terminal(crate::view::TermView {
            preview: false,
            term: Arc::new(Blank),
            buffer: BufferId::default(),
            cols: 10,
            rows: 2,
            state: crate::term::TermState::default(),
            overlay: Arc::default(),
        });
        view.geom.gutter_w = 0;
        view.header = Some(Arc::new(DisplayRow::new(RowKind::Header, 20, 15).sealed()));
        f.views[0] = Arc::new(view);
        // The grid starts after the 8 px fringe and below the 20 px header.
        let hit = hit_test(&f, 8.0 + 8.0 * 3.0 + 5.0, 20.0 + 20.0 + 7.0).unwrap();
        assert_eq!(
            (hit.area, hit.row, hit.target),
            (
                HitArea::Terminal,
                1,
                HitTarget::Cell {
                    col: 3,
                    px: (29, 27),
                    cell: (8, 20)
                }
            )
        );
        let left = hit_test(&f, 3.0, 45.0).unwrap();
        assert_eq!(
            left.target,
            HitTarget::Cell {
                col: 0,
                px: (0, 25),
                cell: (8, 20)
            },
            "the fringe is column 0"
        );
        let right = hit_test(&f, 500.0, 45.0).unwrap();
        assert!(
            matches!(right.target, HitTarget::Cell { col: 9, .. }),
            "past the grid is its last column"
        );
        assert_eq!(hit_test(&f, 100.0, 5.0).unwrap().area, HitArea::Header);
    }
}
