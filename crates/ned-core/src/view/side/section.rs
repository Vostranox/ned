// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Foldable sections of a side column. Their view and buffer stay alive through a fold or move.

use ned_base::{BufferId, ViewId};
use ned_display::MetricsTable;
use serde::{Deserialize, Serialize};

use super::{Side, SideSpec, SideWindow, assumed_cols, find, ops, recompose, sides_mut, tab, windows};
use crate::face::scale;
use crate::option::{OptType, opt};
use crate::registry::{RegisterError, Registrar};
use crate::{CmdError, Cx, Editor, Value};

crate::option_enum! {
    /// The column a panel opens in.
    #[derive(Default, Hash)]
    pub enum Position {
        /// Left of the main windows.
        #[default]
        Left = "left",
        /// Right of the main windows.
        Right = "right",
    }
}

impl From<Position> for Side {
    fn from(value: Position) -> Self {
        match value {
            Position::Left => Self::Left,
            Position::Right => Self::Right,
        }
    }
}

crate::option_enum! {
    /// Font family of the panel text and header.
    #[derive(Default, Hash)]
    pub enum SideFamily {
        /// The proportional UI font.
        #[default]
        Prose = "prose",
        /// The editor's grid font.
        Mono = "mono",
    }
}

crate::declare_options! {
    /// The side of the frame the side column opens on, with the project tree (`\[dir.side]`) and Live
    /// (`\[live.side]`) in it: `left` or `right`. Open panels move at once.
    pub POSITION: Position = "side.position", default Position::Left, scopes GLOBAL, flags PERSIST,
        example Position::Right, apply position_changed;
    /// The width the side column opens with, in frame columns; dragging its divider changes it for the tab.
    pub WIDTH: u32 = "side.width", default 32, scopes GLOBAL, flags PERSIST,
        type OptType::Int { min: 8, max: 400 }, example 40;
    /// The font of the side panels' names, titles and details: `prose`, the proportional UI font
    /// (`font.prose_family`), or `mono`, the editor's grid font (`font.family`). Indentation, chevrons and
    /// icons stay on the panels' cells.
    pub FONT_FAMILY: SideFamily = "side.font_family", default SideFamily::Prose, scopes GLOBAL, flags PERSIST,
        example SideFamily::Mono;
    /// The size of the side panels' text as a share of the other windows': it follows `font.size` and the
    /// text scale (`\[ui.text_scale_adjust]`), to the nearest tenth, their rows, indentation, icons and
    /// headers with it; `side.width` stays in the frame's columns.
    pub FONT_SCALE: f64 = "side.font_scale", default 0.9, scopes GLOBAL, flags PERSIST,
        type OptType::Number { min: 0.5, max: 2.0 }, example 1.0;
}

pub fn placement(ed: &Editor) -> (Position, u16) {
    let (b, v) = (BufferId::default(), ViewId::default());
    (
        opt(ed, POSITION, b, v),
        u16::try_from(opt(ed, WIDTH, b, v)).unwrap_or(u16::MAX),
    )
}

pub fn font(ed: &Editor) -> (SideFamily, f64) {
    let (b, v) = (BufferId::default(), ViewId::default());
    (opt(ed, FONT_FAMILY, b, v), opt(ed, FONT_SCALE, b, v))
}

fn position_changed(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let (position, cols) = placement(ed);
    reposition(ed, position, cols);
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

pub fn apply_font(ed: &mut Editor, buffer: BufferId, family: SideFamily, factor: f64) {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bounded panel scale"
    )]
    let percent = (factor.clamp(0.5, 2.0) * 100.0).round() as u16;
    scale::set_share(ed, buffer, Some(percent));
    if family == SideFamily::Prose {
        super::super::frame::hold_for_prose(ed);
    }
}

pub fn prose(range: std::ops::Range<ned_base::Pos>, face: ned_base::FaceId) -> ned_text::Decoration {
    sized(range, face, 100, Some(ned_text::ProseStyle::Regular))
}

/// `prose` selects the proportional font's style. `None` keeps the text on the grid.
pub fn sized(
    range: std::ops::Range<ned_base::Pos>,
    face: ned_base::FaceId,
    pct: u16,
    prose: Option<ned_text::ProseStyle>,
) -> ned_text::Decoration {
    ned_text::Decoration {
        kind: ned_text::DecorKind::Sized {
            face,
            height_pct: pct,
            prose,
        },
        ..ned_text::Decoration::highlight(range, face)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Section {
    Files,
    Live,
}

/// State belonging to a section in one tab. Its last expanded share is the side window's `rows`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SectionState {
    pub kind: Section,
    pub collapsed: bool,
}

impl SectionState {
    /// Ignore a saved fold on a section without a header. Live's groups fold individually.
    pub fn folded(self) -> bool {
        self.collapsed && self.kind.title().is_some()
    }
}

impl Section {
    pub(crate) fn title(self) -> Option<&'static str> {
        match self {
            Section::Files => Some("Files"),
            Section::Live => None,
        }
    }
}

/// Per-tab preferences that outlive the window they were set in.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidePreferences {
    /// Widths set by resizing, left side first.
    pub(super) widths: [Option<u16>; 2],
    /// Windows hidden together by the side-window toggle, in their opening order.
    pub(super) stowed: Vec<SideSpec>,
    /// Last expanded shares and folds of temporarily closed sections.
    pub(super) closed: Vec<(SectionState, Option<u16>)>,
}

impl SidePreferences {
    pub(crate) fn recorded(&self, ed: &Editor) -> Self {
        let mut saved = self.clone();
        saved.stowed.retain_mut(|w| {
            let Some(b) = w.resolve(ed).and_then(|id| ed.buffers.get(id)) else {
                return false;
            };
            w.name = b.name().to_string();
            true
        });
        saved
    }

    pub(crate) fn resolve_names(&mut self, ed: &Editor, made: &std::collections::HashMap<String, BufferId>) {
        self.stowed.retain_mut(|w| {
            let Some(buf) = made.get(&w.name).copied() else {
                return false;
            };
            w.buffer = Some(buf);
            if let Some(b) = ed.buffers.get(buf) {
                w.name = b.name().to_string();
            }
            true
        });
    }

    pub(crate) fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub(super) fn width(&self, side: Side) -> Option<u16> {
        self.widths[usize::from(side == Side::Right)]
    }

    pub(super) fn remember_width(&mut self, side: Side, cols: u16) {
        self.widths[usize::from(side == Side::Right)] = Some(cols);
    }
}

impl Section {
    pub(crate) fn of(ed: &Editor, buf: BufferId) -> Option<Self> {
        ed.buffers.get(buf)?.ext.get::<Self>().copied()
    }

    pub fn window(self, ed: &Editor) -> Option<ViewId> {
        let frame = ed.focused_frame()?;
        windows(ed, frame, ed.frames.get(frame)?.current)
            .iter()
            .find(|w| w.section.is_some_and(|s| s.kind == self))
            .map(|w| w.view)
    }

    pub(super) fn slot(self, open: &[SideWindow], side: Side) -> i32 {
        match self {
            Self::Files => 0,
            Self::Live
                if open
                    .iter()
                    .any(|w| w.side == side && w.section.is_some_and(|s| s.kind == Self::Files)) =>
            {
                -1
            }
            Self::Live => 1,
        }
    }

    pub(super) fn opened(self, windows: &mut [SideWindow], side: Side) {
        // Files owns slot zero. When it joins Live, the older section goes below it.
        if self == Section::Files
            && let Some(live) = windows
                .iter_mut()
                .find(|w| w.side == side && w.section.is_some_and(|s| s.kind == Section::Live))
        {
            live.slot = 1;
        }
    }
}

/// Record the move separately in each tab so each can undo it independently.
pub fn reposition(ed: &mut Editor, position: Position, requested: u16) {
    let side = Side::from(position);
    let tabs: Vec<_> = ed
        .frames
        .iter()
        .flat_map(|(f, frame)| (0..frame.tabs.len()).map(move |i| (f, i)))
        .collect();
    for (frame, index) in tabs {
        if !windows(ed, frame, index)
            .iter()
            .any(|w| w.side != side && w.section.is_some())
        {
            continue;
        }
        tab::before_change_at(ed, frame, index);
        if let Some(state) = sides_mut(ed, frame, index) {
            let cols = state.preferences.width(side).unwrap_or(requested);
            // Keep the slots so Files and Live stay in the same order on the new side.
            for w in state.windows.iter_mut().filter(|w| w.section.is_some()) {
                w.side = side;
                w.cols = cols;
            }
        }
        recompose(ed, frame, index, assumed_cols(ed, frame, index));
        ops::layout_changed(ed, frame);
    }
}

/// Folds or unfolds the section without disturbing its expanded share or its selection.
pub fn collapse(ed: &mut Editor, view: ViewId) -> Result<(), CmdError> {
    let loc = ops::locate(ed, view).ok_or_else(no_section)?;
    find(ed, loc.frame, loc.tab, view)
        .and_then(|w| w.section)
        .filter(|s| s.kind.title().is_some())
        .ok_or_else(|| CmdError::user("This panel has no header to fold"))?;
    tab::before_change_at(ed, loc.frame, loc.tab);
    let section = sides_mut(ed, loc.frame, loc.tab)
        .and_then(|s| s.windows.iter_mut().find(|w| w.view == view))
        .and_then(|w| w.section.as_mut())
        .ok_or_else(no_section)?;
    section.collapsed = !section.collapsed;
    ops::layout_changed(ed, loc.frame);
    Ok(())
}

/// Selects the following open section in visual order, including folded headers.
pub fn next(ed: &mut Editor, view: ViewId) -> Result<(), CmdError> {
    let loc = ops::locate(ed, view).ok_or_else(no_section)?;
    let mut sections: Vec<_> = windows(ed, loc.frame, loc.tab)
        .iter()
        .filter(|s| s.section.is_some())
        .collect();
    sections.sort_by_key(|s| (s.side == Side::Right, s.slot));
    let at = sections
        .iter()
        .position(|s| s.view == view)
        .ok_or_else(no_section)?;
    let view = sections[(at + 1) % sections.len()].view;
    ops::select(ed, view)?;
    Ok(())
}

fn no_section() -> CmdError {
    CmdError::user("This window has no side section")
}

/// The header's hit area uses frame rows. Padding must fit inside it.
pub(crate) fn header_rows(ed: &Editor, view: ViewId, metrics: &MetricsTable) -> u32 {
    let height = ed.views.get(view).map_or(metrics.cell_h, |v| {
        metrics.cell_height(metrics.size(scale::buffer_text_pct(ed, v.buffer)))
    });
    u32::from(height)
        .div_ceil(u32::from(metrics.cell_h.max(1)))
        .max(1)
}
