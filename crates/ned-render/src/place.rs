// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Place slots in layer order. Glyphs can overhang adjacent rows within the same area.
//! Images draw after their layer's slots and clip to their container.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use ned_display::{
    Advance, CursorDraw, DisplayRow, FloatSnap, FrameSnap, Image, ImageFit, ImageId, RectPx, StyleId,
    TermView, ViewContent, ViewSnap,
};
use rustc_hash::FxHasher;
use smallvec::SmallVec;

use crate::paint::{to_i32, width_between};

#[derive(Clone, Copy)]
pub(crate) enum Content<'f> {
    Row(&'f DisplayRow),
    Term {
        term: &'f TermView,
        y: u16,
        /// Cell width and height at the view's text scale.
        cell: (u16, u16),
        /// Unselected views draw a hollow cursor.
        selected: bool,
    },
    FloatFrame(&'f FloatSnap),
    Dividers(&'f [RectPx], StyleId),
}

/// Bounds are half-open pixel ranges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Body {
    pub gutter: Option<(i32, i32)>,
    pub fringes: [(i32, i32); 2],
    /// The column for version-control marks at the left fringe's outer edge.
    pub vcs: (i32, i32),
    pub bar: u8,
    /// The view's edges `[left, right)`, margins included; the left edge is the origin of margin runs.
    pub view: (i32, i32),
    /// Percentage of the frame's font size.
    pub text_scale: Option<u16>,
    pub grid: Advance,
    /// The hash of the fields above, made once per view so a row's signature hashes one number.
    pub key: u64,
}

impl Body {
    fn new(
        gutter: Option<(i32, i32)>,
        fringes: [(i32, i32); 2],
        vc_bar_width: u8,
        view: (i32, i32),
        (text_scale, grid): (Option<u16>, Advance),
    ) -> Body {
        // The fringe is 8 logical pixels wide, so its width gives the frame's scale.
        let (left, right) = fringes[0];
        let fringe = right.saturating_sub(left);
        let width = (i32::from(vc_bar_width) * fringe + 4) / 8;
        let bar = width.clamp(1, (fringe / 2).max(1));
        // A removal's wedge extends two logical pixels past the bar.
        let wedge = bar + 2 * ((fringe + 4) / 8);
        let vcs = (left, (left + wedge).min(right));
        let bar = u8::try_from(bar).unwrap_or(u8::MAX);
        let mut h = FxHasher::default();
        (gutter, fringes, vcs, bar, view, text_scale, grid).hash(&mut h);
        Body {
            gutter,
            fringes,
            vcs,
            bar,
            view,
            text_scale,
            grid,
            key: h.finish(),
        }
    }
}

pub(crate) struct Placement<'f> {
    pub content: Content<'f>,
    /// Where x = 0 of the row's runs is (the text area's left edge for a body row).
    pub x: i32,
    pub y: i32,
    /// The right edge of the row's area, where `extend` fills end.
    pub right: i32,
    pub body: Option<Body>,
    /// The area's vertical bounds `[top, bottom)`, which can span several rows.
    pub clip: (i32, i32),
    /// The cursors on the row, x relative to the row's origin.
    pub cursors: SmallVec<[CursorDraw; 1]>,
    /// The layer: 0 for the windows, 1 for their dividers, then one per float.
    pub layer: u16,
}

impl Placement<'_> {
    /// Terminal backgrounds extend into the outer padding.
    pub fn body_rect(&self) -> Option<RectPx> {
        let (x, right) = self.body?.view;
        let (y, bottom) = self.clip;
        Some(RectPx {
            x,
            y,
            w: width_between(x, right),
            h: width_between(y, bottom),
        })
    }

    pub fn signature(&self, content: u64) -> u64 {
        let mut h = FxHasher::default();
        let body = self.body.map(|b| b.key);
        (content, self.x, self.y, self.right, body, self.clip, self.layer).hash(&mut h);
        self.cursors.as_slice().hash(&mut h);
        h.finish()
    }
}

pub(crate) fn float_frame_hash(float: &FloatSnap) -> u64 {
    let mut h = FxHasher::default();
    (float.rect, float.border, float.scrollbar, float.bar).hash(&mut h);
    (
        float.radius,
        float.shadow,
        float.padding_px,
        float.fill,
        float.pane,
    )
        .hash(&mut h);
    h.finish()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ImageDraw {
    pub id: ImageId,
    pub fit: ImageFit,
    pub rect: RectPx,
    pub clip: RectPx,
    pub layer: u16,
}

pub(crate) struct Placed<'f> {
    pub slots: Vec<Placement<'f>>,
    pub images: Vec<ImageDraw>,
    /// Floats wholly inside the echo area cover only its background and share the frame's opacity.
    pub own_floats: Vec<u16>,
}

pub(crate) fn dividers_hash(dividers: &[RectPx], style: StyleId) -> u64 {
    let mut h = FxHasher::default();
    (dividers, style).hash(&mut h);
    h.finish()
}

/// Slots draw in arena order, which can change. Keep dividers in a separate layer
/// so a view's last row or column cannot cover them.
pub(crate) const DIVIDERS: u16 = 1;

/// `window` includes outer padding in frame coordinates.
pub(crate) fn placements<'f>(frame: &'f FrameSnap, window: RectPx, expected: usize) -> Placed<'f> {
    let mut out = Vec::with_capacity(expected);
    let mut images = Vec::new();
    let place_prompt = |prompt: &'f ViewSnap, layer, out: &mut Vec<Placement<'f>>, images: &mut Vec<_>| {
        place_view(prompt, prompt.geom.rect, frame.vc_bar_width, layer, out);
        if let ViewContent::Text(text) = &prompt.content {
            place_images(&text.images, prompt.text_area(), layer, images);
        }
    };
    for view in &frame.views {
        let bounds = match &view.content {
            ViewContent::Terminal(term) if !term.preview => terminal_bounds(frame, view.geom.rect, window),
            _ => view.geom.rect,
        };
        place_view(view, bounds, frame.vc_bar_width, 0, &mut out);
        if let ViewContent::Text(text) = &view.content {
            place_images(&text.images, view.text_area(), 0, &mut images);
        }
    }
    if let Some(bar) = &frame.mode_line {
        let rect = bar.rect;
        let padding = rect.h.saturating_sub(u32::from(bar.row.height)) / 2;
        out.push(chrome(
            &bar.row,
            rect.x,
            rect.y.saturating_add_unsigned(padding),
            rect.right(),
            (rect.y, rect.bottom()),
            0,
        ));
    }
    match frame.echo.own_prompt() {
        Some(prompt) => place_prompt(prompt, 0, &mut out, &mut images),
        None => stack(&frame.echo.rows, frame.echo.rect, 0, &mut out),
    }
    // Split lines can start above the first cell, in the frame padding.
    let clip = (i32::MIN, to_i32(frame.size_px.1));
    if let Some(bar) = &frame.mode_line {
        let hairline = Content::Dividers(std::slice::from_ref(&bar.hairline), bar.hairline_style);
        out.push(area(hairline, (0, 0, 0), clip, DIVIDERS));
    }
    if !frame.dividers.is_empty() {
        out.push(area(
            Content::Dividers(&frame.dividers, frame.divider),
            (0, 0, 0),
            clip,
            DIVIDERS,
        ));
    }
    // A prompt shown inside a card is drawn over the floats up to that card's z.
    let mut hosted = frame.echo.hosted_prompt();
    let mut floats: Vec<&Arc<FloatSnap>> = frame.floats.iter().collect();
    floats.sort_by_key(|f| f.z);
    let mut layer = DIVIDERS;
    let mut own_floats = Vec::new();
    for float in floats {
        if let Some((prompt, _)) = hosted.take_if(|(_, over)| float.z > *over) {
            place_prompt(prompt, layer, &mut out, &mut images);
        }
        layer = layer.saturating_add(1);
        if inside(float.rect, frame.echo.rect) {
            own_floats.push(layer);
        }
        place_float(float, layer, &mut out);
        place_images(&float.images, float.content_box(), layer, &mut images);
    }
    if let Some((prompt, _)) = hosted {
        place_prompt(prompt, layer, &mut out, &mut images);
    }
    Placed {
        slots: out,
        images,
        own_floats,
    }
}

fn inside(rect: RectPx, area: RectPx) -> bool {
    area.w > 0
        && area.h > 0
        && rect.x >= area.x
        && rect.y >= area.y
        && rect.right() <= area.right()
        && rect.bottom() <= area.bottom()
}

fn place_images(images: &[Image], container: RectPx, layer: u16, out: &mut Vec<ImageDraw>) {
    out.extend(images.iter().map(|image| ImageDraw {
        id: image.id,
        fit: image.fit,
        rect: RectPx {
            x: container.x.saturating_add(image.rect.x),
            y: container.y.saturating_add(image.rect.y),
            ..image.rect
        },
        clip: container,
        layer,
    }));
}

/// Only outside edges meet the window padding. The full row includes the echo area's two fringes.
fn terminal_bounds(frame: &FrameSnap, rect: RectPx, window: RectPx) -> RectPx {
    let echo = frame.echo.rect;
    let right = echo.right().saturating_add(echo.x);
    let x = if rect.x == 0 { window.x } else { rect.x };
    let y = if rect.y == 0 { window.y } else { rect.y };
    let end = if rect.right() == right || rect.right() == to_i32(frame.size_px.0) {
        window.right()
    } else {
        rect.right()
    };
    let bottom = if rect.bottom() == to_i32(frame.size_px.1) {
        window.bottom()
    } else {
        rect.bottom()
    };
    RectPx {
        x,
        y,
        w: width_between(x, end),
        h: width_between(y, bottom),
    }
}

fn place_view<'f>(
    view: &'f ViewSnap,
    bounds: RectPx,
    vc_bar_width: u8,
    layer: u16,
    out: &mut Vec<Placement<'f>>,
) {
    let geom = &view.geom;
    let rect = geom.rect;
    let (text_x, top, right, bottom) = view.text_edges();
    let margin_l = i32::from(geom.margin_w[0]);
    let [fringe_l, fringe_r] = geom.fringe_w.map(i32::from);
    let body = Body::new(
        (geom.gutter_w > 0).then(|| (text_x.saturating_sub(i32::from(geom.gutter_w)), text_x)),
        [
            (rect.x + margin_l, rect.x + margin_l + fringe_l),
            (right, right + fringe_r),
        ],
        vc_bar_width,
        (bounds.x, bounds.right()),
        (geom.text_scale, geom.grid()),
    );
    if let Some(header) = &view.header {
        let mut placed = chrome(header, rect.x, rect.y, rect.right(), (rect.y, top), layer);
        // The header shares the body's scale even though it has no gutter, fringe marks or margins.
        if geom.scaled_header {
            placed.body = Some(body);
        }
        out.push(placed);
    }
    match &view.content {
        ViewContent::Text(text) => {
            let mut cursors: SmallVec<[CursorDraw; 4]> = text.cursors.iter().copied().collect();
            cursors.sort_by_key(|c| c.row);
            let mut next_cursor = 0;
            let mut y = top.saturating_add(text.top_px);
            for (index, row) in text.rows.iter().enumerate() {
                if y >= bottom {
                    break;
                }
                let index = u32::try_from(index).unwrap_or(u32::MAX);
                let mut on_row = SmallVec::new();
                while next_cursor < cursors.len() && cursors[next_cursor].row <= index {
                    if cursors[next_cursor].row == index {
                        on_row.push(cursors[next_cursor]);
                    }
                    next_cursor += 1;
                }
                out.push(Placement {
                    content: Content::Row(row),
                    x: text_x,
                    y,
                    right,
                    body: Some(body),
                    clip: (top, bottom),
                    cursors: on_row,
                    layer,
                });
                y = y.saturating_add(i32::from(row.height));
            }
        }
        ViewContent::Terminal(term) => {
            let cell = (geom.cell_w.max(1), geom.cell_h.max(1));
            let clip = (
                if view.header.is_some() { top } else { bounds.y },
                if view.mode_line.is_some() {
                    bottom
                } else {
                    bounds.bottom()
                },
            );
            for y in 0..term.rows {
                let row_top = top.saturating_add(i32::from(y) * i32::from(cell.1));
                if row_top >= bottom {
                    break;
                }
                out.push(Placement {
                    content: Content::Term {
                        term,
                        y,
                        cell,
                        selected: view.selected,
                    },
                    x: text_x,
                    y: row_top,
                    right,
                    body: Some(body),
                    clip,
                    cursors: SmallVec::new(),
                    layer,
                });
            }
        }
    }
    if let Some(mode_line) = &view.mode_line {
        let own_row = (bottom, rect.bottom());
        out.push(chrome(mode_line, rect.x, bottom, rect.right(), own_row, layer));
    }
}

fn place_float<'f>(float: &'f FloatSnap, layer: u16, out: &mut Vec<Placement<'f>>) {
    let rect = float.rect;
    let frame = Content::FloatFrame(float);
    // The shadow extends beyond the card by the blur and the offset.
    let (above, below) = float.shadow.map_or((0, 0), |s| {
        let (blur, dy) = (i32::from(s.blur_px), i32::from(s.offset_px.1));
        (blur - dy.min(0), blur + dy.max(0))
    });
    out.push(area(
        frame,
        (rect.x, rect.y, rect.right()),
        (rect.y.saturating_sub(above), rect.bottom().saturating_add(below)),
        layer,
    ));
    let rows = float.rows_box();
    if let Some((term, cell)) = &float.terminal {
        for y in 0..term.rows {
            let top = rows.y + i32::from(y) * i32::from(cell.1);
            out.push(area(
                Content::Term {
                    term,
                    y,
                    cell: *cell,
                    selected: true,
                },
                (rows.x, top, rows.right()),
                (rows.y, rows.bottom()),
                layer,
            ));
        }
    } else {
        stack(&float.rows, rows, layer, out);
    }
}

fn chrome(row: &DisplayRow, x: i32, y: i32, right: i32, clip: (i32, i32), layer: u16) -> Placement<'_> {
    area(Content::Row(row), (x, y, right), clip, layer)
}

fn area(content: Content<'_>, (x, y, right): (i32, i32, i32), clip: (i32, i32), layer: u16) -> Placement<'_> {
    Placement {
        content,
        x,
        y,
        right,
        body: None,
        clip,
        cursors: SmallVec::new(),
        layer,
    }
}

fn stack<'f>(rows: &'f [Arc<DisplayRow>], rect: RectPx, layer: u16, out: &mut Vec<Placement<'f>>) {
    let mut y = rect.y;
    for row in rows {
        if y >= rect.bottom() {
            break;
        }
        out.push(chrome(
            row,
            rect.x,
            y,
            rect.right(),
            (rect.y, rect.bottom()),
            layer,
        ));
        y = y.saturating_add(i32::from(row.height));
    }
}
