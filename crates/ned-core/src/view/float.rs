// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Floats never take keyboard focus. Keep each frame's floats sorted by z so later floats
//! can anchor to earlier ones.
//! Placement can shrink a float to fit the frame without changing its requested size in cells.

use ned_base::{BufferId, ColumnUnit, FaceId, FrameId, ViewId};
use ned_display::Rgba;
use ned_text::{DecorKind, DecorScope, Decoration, Gravity, Text};
use smallvec::smallvec;

use super::view::ViewRole;
use super::window::CellRect;
use crate::editor::{Editor, RouteChange};
use crate::face::{ColorRef, FaceSpec};
use crate::registry::{RegisterError, Registrar};

pub use ned_display::float::{PaneSide, Z_DOCS, Z_PICKER, Z_POPUP, Z_TOASTS};

pub const MAX_ROWS: u16 = 25;

const TAB_CELLS: u32 = 8;

pub const CARD_BORDER_FACE: &str = "popup-border";

pub const CARD_SHADOW_FACE: &str = "popup-shadow";

pub const CARD_FILL_FACE: &str = "completion-popup";

const CARD_RADIUS: u16 = 8;

const CARD_PADDING: u16 = 4;

/// The padding of picker, menu and key hint cards in logical pixels.
const SURFACE_PADDING: u16 = 8;

/// Leave the frame visible around the card. Match the picker's `SIZE` fraction.
pub const CARD_COLS_SHARE: (u32, u32) = (9, 10);

pub fn card_cols(cols: u32) -> u32 {
    (cols * CARD_COLS_SHARE.0 / CARD_COLS_SHARE.1).max(1)
}

/// A card's shadow blur and offset in logical pixels, with extra depth for dark themes.
const CARD_SHADOW: (u16, (i16, i16)) = (10, (0, 4));

/// Leave a row each for the mode line, echo area and shadow.
const BOTTOM_ROWS: u32 = 3;

const TOP_SHARE: u32 = 10;

pub fn top_row(frame_rows: u32, rows: u32, room: u32) -> u32 {
    let below = (frame_rows / TOP_SHARE).max(room).max(1);
    below.min(frame_rows.saturating_sub(rows) / 2)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloatAnchor {
    Cursor,
    View,
    Frame,
    Top,
    Bottom,
    Beside,
    /// Overlay the origin's bottom rows for a preview below the list.
    Below,
}

impl FloatAnchor {
    pub fn default_z(self) -> u16 {
        match self {
            FloatAnchor::Cursor => Z_POPUP,
            FloatAnchor::View | FloatAnchor::Beside | FloatAnchor::Below => Z_DOCS,
            FloatAnchor::Frame | FloatAnchor::Top | FloatAnchor::Bottom => Z_PICKER,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Float {
    pub view: ViewId,
    pub z: u16,
    pub anchor: FloatAnchor,
    pub border: Option<FaceId>,
    /// Defaults to the selected window at open time. Prompts and other floats can also be origins.
    pub origin: Option<ViewId>,
    /// Its size in cells, border excluded: columns, rows.
    pub size: (u16, u16),
    /// Signed column offset to align candidates with the text they complete.
    pub shift: i16,
    /// Owner-supplied (first row, row count) for popups whose buffers contain only visible rows.
    pub scrollbar: Option<(u16, u16)>,
    /// Use the view's scroll position instead of the supplied thumb.
    pub scrollbar_follows: bool,
    pub look: FloatLook,
    /// The divider follows this many columns (`Right`) or rows (`Below`).
    pub pane: Option<(PaneSide, u16)>,
}

/// Logical pixels until redisplay scales them to physical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FloatLook {
    pub radius: u16,
    pub shadow: Option<FloatLookShadow>,
    /// Padding extends the float without reducing its text area.
    pub padding_px: u16,
    /// Zero leaves no room for the frame between the rows and their anchor.
    pub gap_px: u16,
    pub fill: Option<FaceId>,
}

impl FloatLook {
    pub fn scaled(self, scale: f32) -> FloatLook {
        let px = |n: u16| scale_px(f32::from(n), scale);
        FloatLook {
            radius: px(self.radius),
            shadow: self.shadow.map(|s| FloatLookShadow {
                blur_px: px(s.blur_px),
                offset_px: (
                    scale_px(f32::from(s.offset_px.0), scale),
                    scale_px(f32::from(s.offset_px.1), scale),
                ),
                ..s
            }),
            padding_px: px(self.padding_px),
            gap_px: px(self.gap_px),
            ..self
        }
    }
}

fn scale_px<T: TryFrom<i32> + Default>(n: f32, scale: f32) -> T {
    T::try_from((n * scale.max(0.0)).round() as i32).unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FloatLookShadow {
    /// Its colour: the face's background, or its foreground when it has none (`popup-shadow`).
    pub face: FaceId,
    pub blur_px: u16,
    pub offset_px: (i16, i16),
}

/// New floats appear above existing floats at the same layer.
pub fn open(
    ed: &mut Editor,
    frame: FrameId,
    buffer: BufferId,
    anchor: FloatAnchor,
    z: u16,
) -> Option<ViewId> {
    let size = fit(ed.buffers.get(buffer)?.text(), MAX_ROWS);
    open_sized(ed, frame, buffer, anchor, z, size)
}

pub fn open_sized(
    ed: &mut Editor,
    frame: FrameId,
    buffer: BufferId,
    anchor: FloatAnchor,
    z: u16,
    size: (u16, u16),
) -> Option<ViewId> {
    ed.buffers.get(buffer)?;
    let origin = ed.frames.get(frame)?.tab().map(|t| t.selected);
    let view = ed.create_view(buffer, ViewRole::Float(z), 0);
    let floats = &mut ed.frames.get_mut(frame)?.floats;
    let at = floats.partition_point(|f| f.z <= z);
    floats.insert(
        at,
        Float {
            view,
            z,
            anchor,
            border: None,
            origin,
            size: (size.0.max(1), size.1.max(1)),
            shift: 0,
            scrollbar: None,
            scrollbar_follows: false,
            look: FloatLook::default(),
            pane: None,
        },
    );
    ed.routing_changed(RouteChange::Window);
    Some(view)
}

fn float_mut(ed: &mut Editor, view: ViewId) -> Option<&mut Float> {
    ed.frames
        .iter_mut()
        .find_map(|(_, f)| f.floats.iter_mut().find(|fl| fl.view == view))
}

pub fn resize(ed: &mut Editor, view: ViewId, size: (u16, u16)) -> bool {
    let Some(float) = float_mut(ed, view) else {
        return false;
    };
    let size = (size.0.max(1), size.1.max(1));
    if float.size != size {
        float.size = size;
        ed.routing_changed(RouteChange::Window);
    }
    true
}

pub fn set_pane(ed: &mut Editor, view: ViewId, pane: Option<(PaneSide, u16)>) -> bool {
    let Some(float) = float_mut(ed, view) else {
        return false;
    };
    if float.pane != pane {
        float.pane = pane;
        ed.routing_changed(RouteChange::Window);
    }
    true
}

pub fn set_scrollbar(ed: &mut Editor, view: ViewId, thumb: Option<(u16, u16)>) -> bool {
    let Some(float) = float_mut(ed, view) else {
        return false;
    };
    if float.scrollbar != thumb {
        float.scrollbar = thumb;
        ed.routing_changed(RouteChange::Window);
    }
    true
}

pub fn follow_scroll(ed: &mut Editor, view: ViewId) -> bool {
    let Some(float) = float_mut(ed, view) else {
        return false;
    };
    if !float.scrollbar_follows {
        float.scrollbar_follows = true;
        ed.routing_changed(RouteChange::Window);
    }
    true
}

/// Pin the thumb to the bottom once the last line shows. `None` while the text fits.
pub fn scroll_thumb(top: u32, total: u32, rows: u32) -> Option<(u16, u16)> {
    if total <= rows || rows == 0 {
        return None;
    }
    let (top, total, rows) = (u64::from(top), u64::from(total), u64::from(rows));
    let size = (rows * rows).div_ceil(total).clamp(1, rows);
    let start = if top + rows >= total {
        rows - size
    } else {
        (rows * top / total).min(rows - size)
    };
    Some((
        u16::try_from(start).unwrap_or(u16::MAX),
        u16::try_from(size).unwrap_or(u16::MAX),
    ))
}

pub fn thumb_of(ed: &Editor, float: &Float) -> Option<(u16, u16)> {
    if !float.scrollbar_follows {
        return float.scrollbar;
    }
    let view = ed.views.get(float.view)?;
    let total = ed.buffers.get(view.buffer)?.text().line_count();
    scroll_thumb(view.layout.top().block, total, view.layout.rows())
}

pub fn set_look(ed: &mut Editor, view: ViewId, look: FloatLook) -> bool {
    let Some(float) = float_mut(ed, view) else {
        return false;
    };
    if float.look != look {
        float.look = look;
        // Padding shifts hit targets as well as rows.
        ed.routing_changed(RouteChange::Window);
    }
    true
}

pub fn is_float(ed: &Editor, view: ViewId) -> bool {
    ed.frames
        .iter()
        .any(|(_, f)| f.floats.iter().any(|fl| fl.view == view))
}

pub fn close(ed: &mut Editor, view: ViewId) -> bool {
    let mut found = false;
    for (_, frame) in ed.frames.iter_mut() {
        let before = frame.floats.len();
        frame.floats.retain(|f| f.view != view);
        found |= frame.floats.len() != before;
    }
    if found {
        super::ops::close_view(ed, view);
        ed.routing_changed(RouteChange::Window);
    }
    found
}

pub fn fit(text: &Text, max_rows: u16) -> (u16, u16) {
    let rows = text.line_count().clamp(1, u32::from(max_rows.max(1)));
    let widest = (0..rows)
        .map(|line| {
            let end = text.line_range(line).end;
            text.to_line_col(end, ColumnUnit::Display { tab: TAB_CELLS }).1
        })
        .max()
        .unwrap_or(0);
    let cols = u16::try_from(widest).unwrap_or(u16::MAX).max(1);
    (cols, u16::try_from(rows).unwrap_or(max_rows))
}

/// `at` is the cursor cell, the origin window or an earlier float, in frame cells.
/// `stacked` includes toast spacing. `room` reserves cells for the frame and gap.
/// A `Cursor` or `Beside` float with no space gets zero rows to avoid hiding its anchor.
pub fn place(
    float: &Float,
    frame: (u32, u32),
    at: Option<CellRect>,
    stacked: u32,
    room: (u32, u32),
) -> CellRect {
    let (frame_cols, frame_rows) = (frame.0.max(1), frame.1.max(1));
    let cols = u32::from(float.size.0).min(frame_cols);
    let mut rows = u32::from(float.size.1).min(frame_rows);
    let (col, row) = match (float.anchor, at) {
        (FloatAnchor::Cursor, Some(cursor)) => {
            let below = cursor.row + cursor.rows.max(1);
            let free_below = frame_rows.saturating_sub(below + room.1);
            let free_above = cursor.row.saturating_sub(room.1);
            // Shrink the popup to keep the line being typed visible.
            if rows > free_below && rows > free_above {
                rows = free_below.max(free_above);
            }
            let row = if rows <= free_below || free_below >= free_above {
                below
            } else {
                cursor.row - rows
            };
            let col = i64::from(cursor.col) + i64::from(float.shift);
            (u32::try_from(col.max(0)).unwrap_or(0), row)
        }
        (FloatAnchor::Beside, Some(origin)) => {
            let (right, below) = (origin.col + origin.cols, origin.row + origin.rows);
            let top = origin.row.min(frame_rows.saturating_sub(rows + room.1));
            if right + cols + room.0 <= frame_cols {
                (right, top)
            } else if origin.col >= cols + room.0 {
                (origin.col - cols, top)
            } else if below + rows + room.1 <= frame_rows {
                (origin.col, below)
            } else if origin.row >= rows + room.1 {
                (origin.col, origin.row - rows)
            } else {
                let free_below = frame_rows.saturating_sub(below + room.1);
                let free_above = origin.row.saturating_sub(room.1);
                rows = rows.min(free_below.max(free_above));
                if free_below >= free_above {
                    (origin.col, below)
                } else {
                    (origin.col, origin.row - rows)
                }
            }
        }
        (FloatAnchor::View, Some(window)) => (window.col + window.cols.saturating_sub(cols), window.row),
        (FloatAnchor::Below, Some(origin)) => {
            rows = rows.min(origin.rows).max(1);
            (origin.col, origin.row + origin.rows.saturating_sub(rows))
        }
        (FloatAnchor::Top, _) => ((frame_cols - cols) / 2, top_row(frame_rows, rows, room.1)),
        (FloatAnchor::Bottom, _) => {
            let above = BOTTOM_ROWS + room.1;
            ((frame_cols - cols) / 2, frame_rows.saturating_sub(rows + above))
        }
        _ if float.z >= Z_TOASTS => (frame_cols.saturating_sub(cols + 1), 1 + stacked),
        _ => ((frame_cols - cols) / 2, (frame_rows - rows) / 2),
    };
    CellRect {
        col: col.min(frame_cols - cols),
        row: row.min(frame_rows - rows),
        cols,
        rows,
    }
}

pub fn rounded_look(ed: &Editor) -> FloatLook {
    FloatLook {
        radius: CARD_RADIUS,
        shadow: ed.reg.faces.id(CARD_SHADOW_FACE).map(|face| FloatLookShadow {
            face,
            blur_px: CARD_SHADOW.0,
            offset_px: CARD_SHADOW.1,
        }),
        padding_px: CARD_PADDING,
        ..FloatLook::default()
    }
}

pub fn card_look(ed: &Editor) -> FloatLook {
    FloatLook {
        fill: ed.reg.faces.id(CARD_FILL_FACE),
        padding_px: SURFACE_PADDING,
        ..rounded_look(ed)
    }
}

const FILL_NAMESPACE: &str = "float.card_fill";

/// Use the card background under text so the frame background does not show through.
pub fn fill_lines(ed: &mut Editor, buffer: BufferId) {
    let ns = crate::decor::namespace(ed, FILL_NAMESPACE);
    let Some(face) = ed.reg.faces.id(CARD_FILL_FACE) else {
        return;
    };
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let fill = Decoration {
        range: 0..b.text().len(),
        kind: DecorKind::LineFace { face },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    };
    b.derived().decor.replace(ns, None, vec![fill]);
}

pub fn set_card(ed: &mut Editor, view: ViewId, look: FloatLook) -> bool {
    let border = ed.reg.faces.id(CARD_BORDER_FACE);
    let Some(float) = float_mut(ed, view) else {
        return false;
    };
    if float.look != look || float.border != border {
        float.look = look;
        float.border = border;
        // Padding shifts hit targets as well as rows.
        ed.routing_changed(RouteChange::Window);
    }
    true
}

pub fn card(ed: &mut Editor, view: ViewId) -> bool {
    let look = rounded_look(ed);
    set_card(ed, view, look)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::face::ensure_face(reg.editor(), CARD_FILL_FACE);
    let border = FaceSpec {
        inherit: smallvec![crate::face::ensure_face(reg.editor(), "shadow")],
        ..FaceSpec::default()
    };
    reg.face(CARD_BORDER_FACE, border);
    let shadow = FaceSpec {
        bg: Some(ColorRef::Rgba(Rgba {
            r: 0,
            g: 0,
            b: 0,
            a: 0x90,
        })),
        ..FaceSpec::default()
    };
    reg.face(CARD_SHADOW_FACE, shadow);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn float(anchor: FloatAnchor, z: u16, size: (u16, u16)) -> Float {
        Float {
            view: ViewId::default(),
            z,
            anchor,
            border: None,
            origin: None,
            size,
            shift: 0,
            scrollbar: None,
            scrollbar_follows: false,
            look: FloatLook::default(),
            pane: None,
        }
    }

    #[test]
    fn a_cursor_float_with_no_row_free_on_either_side_has_no_rows() {
        let popup = float(FloatAnchor::Cursor, Z_POPUP, (20, 5));
        let full = CellRect {
            col: 0,
            row: 0,
            cols: 1,
            rows: 24,
        };
        assert_eq!(place(&popup, (80, 24), Some(full), 0, (0, 0)).rows, 0, "hidden");
        let one_free = CellRect { rows: 23, ..full };
        assert_eq!(
            place(&popup, (80, 24), Some(one_free), 0, (0, 0)).rows,
            1,
            "a row fits"
        );
    }
}
