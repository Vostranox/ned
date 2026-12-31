// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `Doc` kinds invalidate cached layout and can change row breaks. `Paint` kinds leave row breaks alone.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, ViewId};

/// Measure variable-pitch text with the advances of the style used to draw it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ProseStyle {
    #[default]
    Regular,
    Bold,
    Italic,
    BoldItalic,
}

impl ProseStyle {
    /// Keep styles in index order for face lookup.
    pub const ALL: [ProseStyle; 4] = [
        ProseStyle::Regular,
        ProseStyle::Bold,
        ProseStyle::Italic,
        ProseStyle::BoldItalic,
    ];

    /// Match the renderer's bold threshold of 600.
    pub fn of(weight: u16, italic: bool) -> ProseStyle {
        match (weight >= 600, italic) {
            (false, false) => ProseStyle::Regular,
            (true, false) => ProseStyle::Bold,
            (false, true) => ProseStyle::Italic,
            (true, true) => ProseStyle::BoldItalic,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct StyledText {
    pub text: Arc<str>,
    /// Faces over byte ranges of `text`; bytes outside every range use the decoration's default face.
    pub faces: Arc<[(Range<u32>, FaceId)]>,
}

impl StyledText {
    pub fn plain(text: &str, face: Option<FaceId>) -> Self {
        Self::shared(Arc::from(text), face)
    }

    pub fn shared(text: Arc<str>, face: Option<FaceId>) -> Self {
        let len = crate::to_u32(text.len());
        Self {
            text,
            faces: face.map_or_else(|| Arc::from([]), |face| Arc::from([(0..len, face)])),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Before,
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CursorRel {
    /// On the first element of the inline text (ghost text).
    BeforeText,
    AfterText,
    /// Inside it, at a byte offset (IME preedit).
    Inside(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EolStyle {
    /// After the line's last row, `gap` cells away (flycheck `eol`).
    Trailing { gap: u16 },
    RightAligned {
        /// Cells kept free at the right edge.
        reserved: u16,
        /// If the full annotation does not fit, fall back to trailing below this many cells.
        min_room: u16,
    },
    /// Truncate trailing text at a word with `…` to keep the right-aligned text intact.
    Yielding { gap: u16 },
    /// Right-align the entire tag or omit it if it does not fit.
    Tag {
        /// The minimum gap between the row's text and the tag, in cells.
        gap: u16,
        /// Cells kept free at the right edge.
        reserved: u16,
        /// The variable-pitch style the text is measured and drawn in; `None` on the monospace grid.
        prose: Option<ProseStyle>,
        /// Prose height as a percentage of the default.
        pct: u16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Placement {
    Above,
    Below,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VRow {
    pub indent: u16,
    pub text: StyledText,
    pub face: Option<FaceId>,
    /// Whether the row's face extends to the edge of the text area.
    pub extend: bool,
}

/// Stored in [`Decoration::data`](super::Decoration::data) for virtual lines from another buffer.
/// These rows never wrap. They support selection and copying, but refuse edits.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CursorRows {
    pub source: BufferId,
    /// One source line per row. The last row stands for any remaining lines.
    pub lines: Range<u32>,
    /// Tab width in columns used to display the source lines.
    pub tab: u32,
    pub refusal: Arc<str>,
    /// Marks the cursor position in the bar.
    pub label: Arc<str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FoldPlaceholder {
    None,
    Row(StyledText),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Reveal {
    #[default]
    Never,
    /// While a search or jump lands inside.
    OnSearch,
    OnPoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FringeSide {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VcsKind {
    Added,
    Changed,
    /// Lines deleted before this one: a wedge on its top edge, where they went.
    Deleted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FringeBitmap {
    /// Continuation of a wrapped line (right fringe).
    RightCurlyArrow,
    /// Continuation from the previous row (left fringe).
    LeftCurlyArrow,
    /// A truncated line continues left.
    LeftArrow,
    /// A truncated line continues right.
    RightArrow,
    /// The current error (`=>`, `locus.next`).
    RightTriangle,
    /// Diagnostics (`>>`).
    DoubleArrow,
    FoldCollapsed,
    FoldExpanded,
    Bookmark,
    Vcs(VcsKind),
    Custom(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FringeItem {
    pub bitmap: FringeBitmap,
    pub face: FaceId,
    /// Of several marks on one row, the highest priority shows.
    pub priority: i16,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DecorKind {
    Highlight {
        face: FaceId,
    },
    /// Halves opacity for all ink, including fringes, margins, replacements and virtual rows.
    LineFade,
    LineFace {
        face: FaceId,
    },
    /// Rounded background under the text. Text frontends fill the row's cells.
    LineShape {
        face: FaceId,
    },
    /// Extends behind fringes, margins and gutter. A line face can cover only the text area.
    LineBand {
        face: FaceId,
    },
    /// Fills attributes left unset by highlights and text faces. Higher priority underlays win.
    Underlay {
        face: FaceId,
    },
    /// Replaces the line number. Empty text blanks the gutter on this line.
    /// The line number's face supplies any attributes the label leaves unset.
    Gutter {
        text: StyledText,
    },
    Fringe {
        side: FringeSide,
        item: FringeItem,
    },
    Sized {
        face: FaceId,
        /// Relative to the default height.
        height_pct: u16,
        /// `None` uses the monospace grid.
        prose: Option<ProseStyle>,
    },
    Inline {
        text: StyledText,
        side: Side,
        cursor: CursorRel,
    },
    /// Hides the range inside one line, optionally showing a replacement (Doc).
    Conceal {
        replacement: Option<StyledText>,
    },
    /// Covers existing cells without moving text.
    Overlay {
        text: StyledText,
    },
    /// Never wraps or adds rows.
    Eol {
        text: StyledText,
        style: EolStyle,
    },
    /// Virtual rows count for scrolling but have no line numbers.
    VirtualLines {
        placement: Placement,
        rows: Arc<[VRow]>,
        wrap: bool,
        embed: Option<ViewId>,
    },
    /// A click or `button.press` runs the command without moving point. The provider supplies styling.
    Button {
        command: Arc<str>,
        /// The command's arguments as JSON text.
        args: Option<Arc<str>>,
    },
    /// Fold ranges hide whole lines.
    Fold {
        placeholder: FoldPlaceholder,
        reveal: Reveal,
    },
}

impl DecorKind {
    /// Whether the layout takes this kind as a `Doc` input. This includes overlays and end-of-line
    /// text even though they leave row breaks alone.
    pub fn moves_rows(&self) -> bool {
        !matches!(
            self,
            DecorKind::Highlight { .. }
                | DecorKind::LineFade
                | DecorKind::LineFace { .. }
                | DecorKind::LineShape { .. }
                | DecorKind::LineBand { .. }
                | DecorKind::Underlay { .. }
                | DecorKind::Gutter { .. }
                | DecorKind::Fringe { .. }
                | DecorKind::Button { .. }
        )
    }
}
