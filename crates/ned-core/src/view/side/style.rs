// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The project tree and Live share a grid measured on Zed's project panel.
//! In read-only panels the current row's band serves as the cursor.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{FaceId, Pos, ViewId};
use ned_display::{Advance, IconShape, MetricsTable, metrics::ProseMetrics};
use ned_text::{DecorKind, DecorScope, Decoration, EolStyle, Gravity, ProseStyle, StyledText};
use unicode_segmentation::UnicodeSegmentation;

use crate::decor::icon::Icon;
use crate::decor::lines::LineSight;
use crate::editor::Editor;
use crate::face::{BoxSpec, ColorRef, FaceSpec, Height, Weight, palette_face};
use crate::registry::{RegisterError, Registrar};

pub const INDENT: usize = 1;

pub const LEAD: usize = 1;

/// The GUI draws one icon over both the glyph and its trailing space.
pub const ICON: usize = 2;

/// A no-break space keeps both icon cells in one text run. An ASCII space would split it.
pub fn icon_text(glyph: &str) -> String {
    format!("{glyph}\u{a0}")
}

pub const NAME: usize = INDENT + LEAD + ICON + 1;

pub const DETAIL_GAP: usize = 1;

pub const TITLE_WEIGHT: u16 = 600;

pub const SHAPES: [IconShape; 11] = [
    IconShape::Folder,
    IconShape::FolderOpen,
    IconShape::File,
    IconShape::ChevronRight,
    IconShape::ChevronDown,
    IconShape::Check,
    IconShape::Close,
    IconShape::Indicator,
    IconShape::IndicatorRing,
    IconShape::Spinner,
    IconShape::Error,
];

pub const CHEVRON_RIGHT: Icon = Icon::new("chevron-right", "\u{eab6}", ">");

pub const CHEVRON_DOWN: Icon = Icon::new("chevron-down", "\u{eab4}", "v");

#[derive(Clone, Copy, Debug)]
pub struct Faces {
    /// Unfocused, then focused.
    pub title: (FaceId, FaceId),
    pub detail: FaceId,
    pub name: FaceId,
    pub icon: FaceId,
    /// Focused, then unfocused.
    pub current: (FaceId, FaceId),
    pub hover: FaceId,
    pub guide: FaceId,
    pub bar: FaceId,
    /// Indexed in [`SHAPES`] order.
    shapes: [FaceId; SHAPES.len()],
}

impl Faces {
    pub fn shape(&self, shape: IconShape) -> FaceId {
        SHAPES
            .iter()
            .position(|s| *s == shape)
            .map_or(self.icon, |at| self.shapes[at])
    }
}

/// Row height and baseline in pixels, including vertical padding.
pub fn row_metrics(cell_h: u16, baseline: u16) -> (u16, u16) {
    let pad = cell_h.div_ceil(10).max(1);
    (cell_h + 2 * pad, baseline + pad)
}

pub fn faces(ed: &Editor) -> Option<Faces> {
    ed.ext.get::<Faces>().copied()
}

pub fn chevron(open: bool) -> (Icon, IconShape) {
    if open {
        (CHEVRON_DOWN, IconShape::ChevronDown)
    } else {
        (CHEVRON_RIGHT, IconShape::ChevronRight)
    }
}

/// Align the header title with the icons in the rows below it.
pub fn header(faces: &Faces, open: bool, title: &str, detail: &str, focused: bool) -> StyledText {
    let (chevron, shape) = chevron(open);
    let mut text = String::new();
    let mut runs = Vec::with_capacity(3);
    let mut push = |text: &mut String, piece: &str, face: FaceId| {
        let start = offset(text.len());
        text.push_str(piece);
        runs.push((start..offset(text.len()), face));
    };
    // The chevron sits a cell further out than the rows' chevrons, leaving a cell before the title.
    push(&mut text, chevron.glyph, faces.shape(shape));
    text.push_str(&" ".repeat(INDENT + LEAD - 1));
    push(
        &mut text,
        title,
        if focused { faces.title.1 } else { faces.title.0 },
    );
    if !detail.is_empty() {
        text.push_str(&" ".repeat(DETAIL_GAP));
        push(&mut text, detail, faces.detail);
    }
    StyledText {
        text: Arc::from(text),
        faces: Arc::from(runs),
    }
}

pub fn current_row(faces: &Faces, sight: &LineSight<'_>, line: u32, f: &mut dyn FnMut(Decoration)) {
    if let Some((current, selected)) = sight.current
        && current == line
    {
        f(current_band(faces, sight.text.line_range(line), selected));
    }
}

pub fn current_band(faces: &Faces, range: Range<Pos>, focused: bool) -> Decoration {
    band(
        range,
        if focused { faces.current.0 } else { faces.current.1 },
        -30,
    )
}

/// Draw the hover band under the current row so the cursor stays visible.
pub fn hover_row(faces: &Faces, line_range: Range<Pos>) -> Decoration {
    band(line_range, faces.hover, -40)
}

fn band(range: Range<Pos>, face: FaceId, priority: i32) -> Decoration {
    Decoration {
        range,
        kind: DecorKind::LineShape { face },
        priority,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    }
}

/// Each guide must line up with its parent folder's chevron.
pub fn tree_indent(faces: &Faces, depth: usize) -> StyledText {
    let mut text = " ".repeat(INDENT);
    let mut runs = Vec::with_capacity(depth);
    for _ in 0..depth {
        let start = offset(text.len());
        text.push('│');
        runs.push((start..offset(text.len()), faces.guide));
        text.push(' ');
    }
    StyledText {
        text: Arc::from(text),
        faces: Arc::from(runs),
    }
}

/// The room for names in one window. Two frames can show the same panel at different widths.
pub struct RowWidth {
    view: ViewId,
    cols: u32,
    grid: Advance,
    prose: Option<Arc<ProseMetrics>>,
    scale: u16,
}

const EDGE_PADDING: u16 = 1;
const GAP: u16 = 2;

impl RowWidth {
    /// Account for panel zoom even before the window's first redisplay.
    pub fn of(ed: &Editor, view: ViewId, metrics: &MetricsTable, prose: bool) -> Option<Self> {
        let buf = ed.views.get(view)?.buffer;
        let (cols, _) = super::ops::body_grid(ed, view, metrics)?;
        let frame = ed.frames.get(super::ops::locate(ed, view)?.frame)?;
        let metrics = frame.metrics.as_deref().unwrap_or(metrics);
        let size = metrics.size(crate::face::scale::buffer_text_pct(ed, buf));
        Some(Self {
            view,
            cols,
            grid: size.grid(),
            prose: metrics.prose.clone().filter(|_| prose),
            scale: size.pct,
        })
    }

    /// Drop the activity before shortening the name, then shrink the padding to keep the state visible.
    /// `column` is the name's starting column, after an ASCII lead, the icon and a space.
    pub fn details(
        &self,
        faces: &Faces,
        start: Pos,
        row: &str,
        column: usize,
        (after, edge, clock): (&str, &str, Option<&str>),
        draw: &mut dyn FnMut(Decoration),
    ) {
        let prose = self.prose.as_deref().map(|m| {
            (
                m,
                ProseStyle::Regular,
                ned_display::scaled_class(self.scale, DETAIL_PCT),
            )
        });
        // Keep the clock on the grid even if the label uses proportional digits.
        let clock_room = clock.map_or(0, |text| ned_layout::tag_width(text, None, self.grid).cells + 1);
        let state = ned_layout::tag_width(edge, prose, self.grid).cells + clock_room;
        let free = self.cols.saturating_sub(state) as usize;
        let padding = free.saturating_sub(ICON).min(usize::from(GAP + EDGE_PADDING)) as u16;
        self.shorten(start, row, column, free - usize::from(padding), draw);

        let end = start + row.len();
        let mut detail = |text: &str, style: EolStyle, priority| {
            if text.is_empty() {
                return;
            }
            let text = StyledText::plain(text, Some(faces.detail));
            draw(Decoration {
                range: end..end,
                kind: DecorKind::Eol { text, style },
                priority,
                scope: DecorScope::View(self.view),
                gravity: (Gravity::Left, Gravity::Right),
                evaporate: false,
                data: None,
            });
        };
        detail(after, EolStyle::Yielding { gap: GAP }, -1);
        let gap = padding.min(GAP);
        let reserved = padding - gap;
        detail(
            edge,
            EolStyle::Tag {
                gap,
                reserved: reserved.saturating_add(u16::try_from(clock_room).unwrap_or(u16::MAX)),
                prose: prose.map(|(_, style, _)| style),
                pct: DETAIL_PCT,
            },
            0,
        );
        if let Some(clock) = clock {
            detail(
                clock,
                EolStyle::Tag {
                    gap: 1,
                    reserved,
                    prose: None,
                    pct: DETAIL_PCT,
                },
                1,
            );
        }
    }

    /// The full name stays in the buffer for navigation, selection and renaming. The icon must
    /// stay real text because a click on a replacement goes to the first byte it hides.
    fn shorten(&self, start: Pos, row: &str, column: usize, room: usize, draw: &mut dyn FnMut(Decoration)) {
        let mut conceal = |range: Range<usize>, replacement: Option<&str>| {
            draw(Decoration {
                kind: DecorKind::Conceal {
                    replacement: replacement.map(|s| StyledText::plain(s, None)),
                },
                scope: DecorScope::View(self.view),
                range: start + range.start..start + range.end,
                priority: 0,
                gravity: (Gravity::Left, Gravity::Right),
                evaporate: false,
                data: None,
            });
        };
        let Some(lead) = column.checked_sub(ICON + 1) else {
            return;
        };
        let Some((space, ' ')) = row.char_indices().nth(column - 1) else {
            return;
        };
        if room <= column {
            let trim = (column - room).min(lead);
            if trim > 0 {
                conceal(0..trim, None);
            }
            conceal(space..row.len(), (room > ICON).then_some("…"));
            return;
        }
        let name = space + 1;
        // Match the per-grapheme rounding of ned_layout::breaks::prose_widths.
        let cell = f64::from(ned_layout::breaks::SUBCELLS);
        let per_px = cell / f64::from(self.grid.px());
        let budget = cell * f64::from(offset(room - column));
        let mut used = 0.0;
        let mut keep = name;
        for (at, cluster) in row[name..].grapheme_indices(true) {
            used += match self.prose.as_deref() {
                Some(m) => (per_px * f64::from(m.cluster(ProseStyle::Regular, cluster, self.scale)))
                    .round()
                    .max(1.0),
                None => cell * f64::from(ned_display::cluster_cells(cluster)),
            };
            if used > budget {
                conceal(keep..row.len(), Some("…"));
                return;
            }
            if used + cell <= budget {
                keep = name + at + cluster.len();
            }
        }
    }
}

pub const DETAIL_PCT: u16 = 90;

fn offset(at: usize) -> u32 {
    u32::try_from(at).unwrap_or(u32::MAX)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let smaller = |spec: FaceSpec| FaceSpec {
        height: Some(Height::Relative(DETAIL_PCT)),
        ..spec
    };
    let title = |fg: &str| {
        smaller(FaceSpec {
            weight: Some(Weight(TITLE_WEIGHT)),
            ..palette_face(Some(fg), None)
        })
    };
    let icon = reg.face("side-icon", palette_face(Some("fg-muted"), None));
    let chevron = reg.face("side-chevron", palette_face(Some("fg-dim"), None));
    let shapes = SHAPES.map(|shape| {
        let colour = match shape {
            IconShape::ChevronRight | IconShape::ChevronDown => chevron,
            _ => icon,
        };
        reg.face(
            &format!("side-icon-{}", shape.name()),
            FaceSpec {
                inherit: smallvec::smallvec![colour],
                icon: Some(shape),
                ..FaceSpec::default()
            },
        )
    });
    let faces = Faces {
        title: (
            reg.face("side-header", title("fg-muted")),
            reg.face("side-header-focused", title("fg")),
        ),
        detail: reg.face("side-detail", smaller(palette_face(Some("fg-dim"), None))),
        name: reg.face("side-name", palette_face(Some("fg"), None)),
        icon,
        current: (
            reg.face(
                "side-current",
                FaceSpec {
                    boxed: Some(BoxSpec {
                        color: Some(ColorRef::Palette(Arc::from("accent"))),
                        width: 1,
                    }),
                    ..palette_face(None, Some("bg-current"))
                },
            ),
            reg.face("side-current-inactive", palette_face(None, Some("bg-current"))),
        ),
        hover: reg.face("side-hover", palette_face(None, Some("bg-alt"))),
        guide: reg.face("side-guide", palette_face(Some("bg-highlight"), None)),
        bar: reg.face("side-header-line", palette_face(None, Some("bg"))),
        shapes,
    };
    reg.extension(faces);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn faces() -> Faces {
        let id = |n: u32| FaceId(n);
        Faces {
            title: (id(1), id(2)),
            detail: id(4),
            name: id(11),
            icon: id(5),
            current: (id(6), id(7)),
            hover: id(9),
            guide: id(10),
            bar: id(8),
            shapes: std::array::from_fn(|i| id(20 + u32::try_from(i).unwrap_or(0))),
        }
    }

    #[test]
    fn a_long_name_leaves_the_state_room_without_splitting_a_grapheme() {
        let mut width = RowWidth {
            view: ViewId::default(),
            cols: 20,
            grid: MetricsTable::fixed(8, 20, 15).grid(),
            prose: None,
            scale: 100,
        };
        let row = "  ?\u{a0} a\u{301}界bc";
        let end = row.len();
        let cut = |width: &RowWidth| {
            let mut cut = None;
            width.details(&faces(), 0, row, NAME, ("", "waiting", None), &mut |d| {
                if matches!(d.kind, DecorKind::Conceal { .. }) {
                    cut = Some(d.range);
                }
            });
            cut
        };
        assert!(cut(&width).is_none());
        width.cols -= 1;
        assert_eq!(cut(&width), Some(end - "bc".len()..end));
        width.cols -= 1;
        assert_eq!(cut(&width), Some(end - "界bc".len()..end));
    }
}
