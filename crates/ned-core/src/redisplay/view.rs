// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Build text and terminal views. Changes to layout inputs or decorator epochs must
//! invalidate the view signature. The frame builds its mode line separately.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, ModeId, Pos, ViewId};
use ned_display::{
    CursorShape, DisplayRow, MetricsTable, Rgba, StyleFlags, StyleId, TermView, TextView, ViewContent,
    ViewGeom, ViewSnap,
};
use ned_layout::build::runs::guides::GuideStyles;
pub use ned_layout::{Blank, Whitespace, line_blanks};
use ned_layout::{
    DecorSource, Doc, GutterStyles, LayoutParams, LineNumbers, NumberMode, Paint, PaintStyles, SizeTable,
    StoreDecor, StyleMerge, StyleSpan, TopWins, WhitespaceStyles, WrapMarks, WrapMode,
};
use ned_text::{DecorKind, Decoration, LiteralColors, SelectionSet, Text};
use rustc_hash::FxHasher;

use super::frame_layout::ViewPlace;
use super::images::ViewImages;
use super::publish::{DEFAULT_BG, style_for, style_of};
use super::sig::{ViewSig, selections_hash};
use super::{HeaderAction, HeaderLine, NoCursor};
use crate::buffer::{Buffer, BufferFlags};
use crate::decor::lines::{LineDecor, WithLines};
use crate::decor::preedit::{Compositions, WithPreedit};
use crate::decor::viewport::{HighlightSink, InstalledDecorator, ViewCtx};
use crate::diagnostics::Underlines;
use crate::editor::Editor;
use crate::event::EventKind;
use crate::face::realize::{FaceRemap, Realizer, span_colors};
use crate::list::align::{self, Aligned, RowsLook};
use crate::list::look::{self, LookPaint};
use crate::option::{INDENT_TABS, TAB_WIDTH, opt};
use crate::registry::{RegisterError, Registrar};
use crate::syntax::state::INDENT_WIDTH;
use crate::term::{self, TermViewSource};
use crate::value::{Handle, Value};
use crate::view::view::{
    ABSOLUTE_NUMBERS, INDENT_GUIDES, LINE_NUMBERS, NO_NUMBERS, ScrollPolicy, TRUNCATE_LINES, VisibleRange,
    WORD_WRAP, shown_range,
};

pub const WHITESPACE_MODE: &str = "whitespace";

/// A buffer whose windows follow the end while point is at or after this anchor.
#[derive(Clone, Copy, Debug)]
pub struct FollowEnd(pub ned_base::AnchorId);

/// Some actions at point need the whole logical line to be readable in this window.
pub struct KeepLineVisible(pub fn(&Editor, ViewId) -> bool);

#[derive(Clone, Debug)]
pub(crate) struct ViewStyles {
    pub(crate) paint: PaintStyles,
    pub(crate) epoch: u64,
    pub(crate) sizes: Arc<SizeTable>,
    pub(crate) metrics_epoch: u64,
    pub(crate) whitespace_mode: Option<ModeId>,
    /// The cells windows lay their text out on at the text scale, when it is not the frame's size.
    pub(crate) text: Option<TextGrid>,
    pub(crate) header: StyleId,
    pub(crate) guides: Option<(GuideStyles, ModeId)>,
    /// Only on-screen builds may update the section that commands address.
    pub(crate) on_screen: bool,
}

impl ViewStyles {
    pub(crate) fn of(
        ed: &Editor,
        epoch: u64,
        sizes: Arc<SizeTable>,
        metrics_epoch: u64,
        text: Option<TextGrid>,
    ) -> Self {
        Self {
            paint: PaintStyles {
                numbers: GutterStyles {
                    number: style_of(ed, "line-number"),
                    current: style_of(ed, "line-number-current-line"),
                },
                escape: style_of(ed, "escape-glyph"),
                fringe: style_of(ed, "fringe"),
                cursor: style_of(ed, "cursor"),
                region: Some(style_of(ed, "region")),
            },
            epoch,
            sizes,
            metrics_epoch,
            whitespace_mode: ed.reg.modes.id(WHITESPACE_MODE),
            text,
            header: style_of(ed, super::HEADER_LINE_FACE),
            guides: ed.reg.modes.id("code").map(|code| {
                let styles = GuideStyles {
                    guide: style_of(ed, "indent-guide"),
                    active: style_of(ed, "indent-guide-active"),
                };
                (styles, code)
            }),
            on_screen: true,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TextGrid {
    pub(crate) pct: u16,
    pub(crate) metrics: MetricsTable,
    pub(crate) sizes: Arc<SizeTable>,
}

impl TextGrid {
    /// Convert the body to text cells while keeping the mode line on the frame grid.
    pub(crate) fn place(&self, place: &ViewPlace, frame: &MetricsTable) -> ViewPlace {
        let geom = place.geom;
        let sides: u32 = geom
            .fringe_w
            .iter()
            .chain(&geom.margin_w)
            .copied()
            .map(u32::from)
            .sum();
        let text_px = geom.rect.w.saturating_sub(sides);
        let body_px = place.rows * u32::from(frame.cell_h.max(1));
        let (cell_w, cell_h) = (self.metrics.cell_w.max(1), self.metrics.cell_h.max(1));
        ViewPlace {
            geom: ViewGeom {
                cell_w,
                advance: Some(self.metrics.grid()),
                cell_h,
                text_scale: (self.pct != 100).then_some(self.pct),
                ..geom
            },
            cols: self.metrics.cols_in(text_px).max(1),
            rows: (body_px / u32::from(cell_h)).max(1),
            ..*place
        }
    }
}

impl TextGrid {
    pub(crate) fn panel(&self) -> TextGrid {
        let (cell_h, baseline) =
            crate::view::side::style::row_metrics(self.metrics.cell_h, self.metrics.baseline);
        TextGrid {
            pct: self.pct,
            metrics: MetricsTable {
                cell_h,
                baseline,
                ..self.metrics.clone()
            },
            sizes: Arc::clone(&self.sizes),
        }
    }
}

pub fn size_table(metrics: &MetricsTable, pct: u16) -> Arc<SizeTable> {
    Arc::new(SizeTable {
        classes: metrics.sizes.clone(),
        prose: metrics.prose.clone(),
        scale: pct,
    })
}

/// Apply list highlights after window remaps so matches stay visible.
#[derive(Debug, Default)]
struct DrawnAs {
    window: FaceRemap,
    list: Vec<(FaceId, FaceId)>,
    region: Option<StyleId>,
    underlines: Option<Underlines>,
}

impl DrawnAs {
    fn of(ed: &Editor, view: ViewId, list: Vec<(FaceId, FaceId)>) -> DrawnAs {
        let window = ed
            .views
            .get(view)
            .map(|v| v.face_remap.clone())
            .unwrap_or_default();
        let region = ed
            .reg
            .faces
            .id("region")
            .map(|face| (face, window.map(face)))
            .and_then(|(face, drawn)| (drawn != face).then(|| style_for(drawn)));
        DrawnAs {
            window,
            list,
            region,
            underlines: ed.ext.get::<Underlines>().copied(),
        }
    }

    fn face(&self, face: FaceId) -> FaceId {
        let listed = |f: FaceId| self.list.iter().find(|(from, _)| *from == f).map(|(_, to)| *to);
        let window = self.window.map(face);
        listed(face).or_else(|| listed(window)).unwrap_or(window)
    }
}

struct Inputs {
    wrap: WrapMode,
    truncated_split: bool,
    marks: Option<WrapMarks>,
    numbers: LineNumbers,
    tab_width: u32,
    /// Zero disables indent guides.
    indent_width: u32,
    whitespace: Option<Whitespace>,
    preedit: Option<(Decoration, u64)>,
    rows: Option<RowsLook>,
    header: Option<HeaderLine>,
    remap: DrawnAs,
    paint: Option<RowsLook>,
}

/// Width in cells reserved for a buffer's gutter labels in each window.
pub struct LabelGutter(pub u32);

impl Inputs {
    fn of(
        ed: &Editor,
        view: ViewId,
        buffer: BufferId,
        place: &ViewPlace,
        look: Look,
        styles: &ViewStyles,
    ) -> Self {
        let rows = match look {
            Look::Window => align::view_look(ed, buffer, view),
            Look::Echo | Look::Prompt => None,
        };
        let listed = rows.is_some();
        let (wrap, truncated_split) = match look {
            Look::Window if listed => (WrapMode::None, false),
            // Keep the unscrolled mode. The layout truncates while scrolled sideways.
            Look::Window => {
                let truncate = opt(ed, TRUNCATE_LINES, buffer, view);
                let word = opt(ed, WORD_WRAP, buffer, view);
                let partial = place.partial_width.filter(|_| {
                    !crate::view::wrap::visual_line(ed, buffer, view)
                        && ed
                            .buffers
                            .get(buffer)
                            .is_none_or(|b| b.ext.get::<FollowEnd>().is_none())
                });
                let wrap = WrapMode::for_view(truncate, word, partial);
                (wrap, !truncate && wrap == WrapMode::None)
            }
            // The echo area grows to fit the wrapped input.
            Look::Echo => (WrapMode::Char, false),
            Look::Prompt => (WrapMode::None, false),
        };
        let whitespace = styles
            .whitespace_mode
            .and_then(|mode| whitespace_in(ed, buffer, view, mode));
        let buf = ed.buffers.get(buffer);
        let numbered = buf.is_some_and(|b| !b.flags.contains(BufferFlags::NO_LINE_NUMBERS));
        let numbers = match look {
            Look::Window => match ed.views.get(view).and_then(|v| v.numbers).or_else(|| {
                let labels = buf?.ext.get::<LabelGutter>()?;
                Some(LineNumbers {
                    mode: NumberMode::Blank,
                    min_digits: labels.0,
                    ..LineNumbers::default()
                })
            }) {
                Some(forced) => forced,
                // The rows show their own line numbers.
                None if listed => LineNumbers::default(),
                None if numbered => line_numbers(&opt(ed, LINE_NUMBERS, buffer, view)),
                None => LineNumbers::default(),
            },
            _ => LineNumbers::default(),
        };
        let marks = Some(
            if listed || crate::view::side::Section::of(ed, buffer).is_some() {
                look::TRUNCATION_MARKS
            } else {
                crate::face::fringe::WRAP_MARKS
            },
        );
        let header = buf
            .and_then(|b| b.ext.get::<HeaderLine>().cloned())
            .or_else(|| match look {
                Look::Window => look::sticky_header(ed, buffer, view),
                Look::Echo | Look::Prompt => None,
            });
        let head = ed.views.get(view).map_or(0, |v| v.sels.primary().head);
        Self {
            wrap,
            truncated_split,
            marks,
            numbers,
            tab_width: opt(ed, TAB_WIDTH, buffer, view).max(1),
            indent_width: if opt(ed, INDENT_GUIDES, buffer, view)
                && let Some((_, code)) = styles.guides
                && buf.is_some_and(|b| crate::mode::def::derived_p(&ed.reg.modes, b.major, code))
            {
                opt(ed, INDENT_WIDTH, buffer, view).max(1)
            } else {
                0
            },
            whitespace,
            preedit: Compositions::of(ed, view, head),
            remap: DrawnAs::of(ed, view, look::match_remap(ed, rows.as_ref())),
            paint: match look {
                Look::Window => look::paint_look(ed, buffer, view),
                Look::Echo | Look::Prompt => None,
            },
            rows,
            header,
        }
    }
}

fn line_numbers(value: &str) -> LineNumbers {
    let mode = match value {
        ABSOLUTE_NUMBERS => NumberMode::Absolute,
        NO_NUMBERS => NumberMode::Off,
        _ => NumberMode::Relative,
    };
    LineNumbers {
        mode,
        ..LineNumbers::RELATIVE
    }
}

/// Inline diffs use the same whitespace marks for removed lines.
pub fn whitespace(ed: &Editor, buffer: BufferId, view: ViewId) -> Option<Whitespace> {
    whitespace_in(ed, buffer, view, ed.reg.modes.id(WHITESPACE_MODE)?)
}

fn whitespace_in(ed: &Editor, buffer: BufferId, view: ViewId, mode: ModeId) -> Option<Whitespace> {
    let on = ed.buffers.get(buffer).is_some_and(|b| b.minors.contains(&mode));
    on.then(|| Whitespace {
        styles: whitespace_styles(ed),
        trailing_only: false,
        indent_tabs: opt(ed, INDENT_TABS, buffer, view),
    })
}

fn whitespace_styles(ed: &Editor) -> WhitespaceStyles {
    let of = |blank: Blank| style_of(ed, blank.face());
    WhitespaceStyles {
        space: of(Blank::Space),
        tab: of(Blank::Tab),
        trailing: of(Blank::Trailing),
        indentation: of(Blank::Indentation),
        space_before_tab: of(Blank::SpaceBeforeTab),
        space_after_tab: of(Blank::SpaceAfterTab),
        empty: of(Blank::Empty),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Look {
    Window,
    Echo,
    /// Float text stays unwrapped.
    Prompt,
}

#[derive(Clone, Debug)]
pub(crate) struct BuiltView {
    pub(crate) sig: ViewSig,
    pub(crate) snap: Arc<ViewSnap>,
}

pub(crate) fn build(
    ed: &mut Editor,
    place: &ViewPlace,
    look: Look,
    focused: bool,
    styles: &ViewStyles,
    (metrics, grid): (&MetricsTable, Option<&TextGrid>),
    memo: Option<&BuiltView>,
) -> Option<BuiltView> {
    let buffer_id = ed.views.get(place.view)?.buffer;
    ed.flush(buffer_id);
    // Measure the terminal body before switching from frame cells to scaled text cells.
    let body_px = place.rows * u32::from(metrics.cell_h.max(1));
    let panel = place.section.filter(|_| look == Look::Window);
    let shows_term = ed
        .buffers
        .get(buffer_id)
        .is_some_and(|b| b.ext.get::<TermViewSource>().is_some());
    let mut place = grid.map_or(*place, |grid| grid.place(place, metrics));
    if shows_term && look == Look::Window {
        // The program draws its own gutter. Keep the last cell clear of the divider.
        place.geom.fringe_w = [0, 0];
        place.geom.margin_w[1] = place.right_divider;
        let width = place.geom.rect.w.saturating_sub(u32::from(place.right_divider));
        place.cols = place.geom.grid().cols_in(width).max(1);
    }
    let place = &place;
    let cursor = cursor_shape(ed, buffer_id, (look, panel.is_some()), focused);
    let mut inputs = Inputs::of(ed, place.view, buffer_id, place, look, styles);
    let whole_line = look == Look::Window
        && ed
            .buffers
            .get(buffer_id)
            .and_then(|b| b.ext.get::<KeepLineVisible>())
            .is_some_and(|keep| (keep.0)(ed, place.view));
    if whole_line && inputs.wrap == WrapMode::None {
        inputs.wrap = WrapMode::Char;
        inputs.truncated_split = false;
    }
    let title_header = shows_term && crate::option::opt(ed, crate::term::TITLE_HEADER, buffer_id, place.view);
    let action = HeaderAction::for_window(place.view, buffer_id, panel, focused);
    let collapsed = action.is_some_and(|a| a.section.folded());
    let header = inputs.header.clone();
    let side_faces = crate::view::side::style::faces(ed);
    let scaled_header = grid.is_some()
        && (panel.is_some()
            || header.as_ref().is_some_and(|h| {
                h.follow_text_scale || crate::face::scale::share_of(ed, buffer_id).is_some()
            }));
    let text = grid.map_or((metrics, &styles.sizes), |grid| (&grid.metrics, &grid.sizes));
    let body_rows = place
        .rows
        .saturating_sub(u32::from(header.is_some() || action.is_some()))
        .max(1);
    configure(&mut ed.views[place.view], place, body_rows, text, &inputs);
    // Find the cursor and mark after wrapping to the new width.
    let on_rows = crate::view::rows::paint_of(ed, place.view);
    let Editor {
        views,
        buffers,
        reg,
        ext,
        ..
    } = ed;
    let view = views.get_mut(place.view)?;
    let buffer = buffers.get(buffer_id)?;
    // Reveal rows inserted above the old top when the whole panel fits.
    if panel.is_some()
        && view.layout.top() != ned_layout::Top::default()
        && buffer.text().line_count() <= body_rows
    {
        view.layout.adjust_top(ned_layout::Top::default());
    }
    // When the frame grows, reveal the question above the input again.
    if look == Look::Echo
        && view.layout.top() != ned_layout::Top::default()
        && crate::prompt::echo::fits(buffer, place.cols, body_rows)
    {
        view.layout.adjust_top(ned_layout::Top::default());
    }
    let ctx = ViewCtx {
        view: place.view,
        buffer: buffer_id,
        text: buffer.text(),
        version: buffer.version(),
        sels: &view.sels,
        selected: focused,
        buffer_ext: &buffer.ext,
        // Shown bytes are known only after scrolling and do not affect the signature.
        shown: &[],
    };
    // After `configure`: an aligned column is a share of the text width the layout has now.
    let store_doc = Aligned::new(
        StoreDecor::doc(buffer.decor(), Some(place.view)),
        buffer,
        inputs.rows.as_ref(),
    );
    let doc_layer = WithPreedit {
        store: store_doc,
        preedit: inputs.preedit.as_ref(),
    };
    // A `Messages` follower may have switched buffers. Scroll before recording the top in the signature.
    if view.reveal_end.take() == Some(buffer_id) {
        let doc = Doc::new(buffer_id, buffer.text(), buffer.version()).decorations(&doc_layer);
        view.layout
            .ensure_visible(&doc, doc.len(), ScrollPolicy::Conservative, 0);
    }
    let current = (buffer.text().line_of(view.sels.primary().head), focused);
    let paint_store = WithLines::new(
        StoreDecor::paint(buffer.decor(), Some(place.view)),
        LineDecor::paint(buffer, current),
    );
    let mut paint_layer = match look::paint_epoch(buffer, inputs.paint.as_ref()) {
        Some(epoch) => LookPaint::new(paint_store, epoch),
        None => LookPaint::plain(paint_store),
    };
    let preview = buffer.ext.get::<term::ScreenPreview>();
    let mut term = match preview {
        Some(p) => buffers.get(p.0).and_then(|b| b.ext.get::<TermViewSource>()),
        None => buffer.ext.get::<TermViewSource>(),
    }
    .cloned();
    let preview = preview.is_some();
    if let Some(term) = term.as_mut()
        && !title_header
    {
        // Before the signature, so that turning the option on or off rebuilds the view.
        term.title = None;
    }
    let images_generation = ViewImages::generation(ext, place.view);
    let mut sig = ViewSig {
        buffer: buffer_id,
        buffer_version: buffer.version(),
        name: Arc::clone(buffer.name()),
        modified: buffer.modified(),
        read_only: buffer
            .flags
            .intersects(BufferFlags::READ_ONLY | BufferFlags::LOADING),
        sels: selections_hash(&view.sels),
        top: view.layout.top(),
        hscroll: view.layout.hscroll(),
        geom: place.geom,
        selected: focused,
        cursor,
        style_epoch: styles.epoch,
        metrics_epoch: styles.metrics_epoch,
        doc_epoch: doc_layer.epoch(),
        paint_epoch: paint_layer.epoch(),
        decor_epoch: decorators_epoch(&reg.hooks.decorators, &ctx),
        wrap: inputs.wrap,
        marks: inputs.marks,
        numbers: inputs.numbers,
        tab_width: inputs.tab_width,
        indent_width: inputs.indent_width,
        whitespace: inputs.whitespace,
        term: term.as_ref().map(TermViewSource::identity),
        images: images_generation,
        header: inputs.header,
        header_action: action,
        rows: on_rows,
    };
    if styles.on_screen {
        view.shown_section = super::SectionTarget::of(buffer, sig.sels);
    }
    if let Some(memo) = memo.filter(|m| m.sig == sig) {
        return Some(memo.clone());
    }
    if collapsed {
        let mut faces = crate::face::built_realizer(ext).map(FaceMerge);
        let mut top = TopWins;
        let merge: &mut dyn StyleMerge = match &mut faces {
            Some(f) => f,
            None => &mut top,
        };
        let mut geom = place.geom;
        geom.scaled_header = scaled_header;
        // A folded section may leave room for only the header text. Shrink its padding first.
        let header_metrics = if scaled_header { text.0 } else { metrics };
        let fitted = u16::try_from(geom.rect.h)
            .ok()
            .filter(|&h| h > 0 && h < header_metrics.cell_h)
            .map(|h| MetricsTable {
                cell_h: h,
                baseline: header_metrics
                    .baseline
                    .saturating_sub((header_metrics.cell_h - h).div_ceil(2)),
                ..header_metrics.clone()
            });
        let row = buffer_header_row(
            &header.unwrap_or_default(),
            action.zip(side_faces.as_ref()),
            &geom,
            styles.header,
            merge,
            fitted.as_ref().unwrap_or(header_metrics),
        );
        geom.rect.h = geom.rect.h.min(u32::from(row.height));
        let snap = Arc::new(ViewSnap {
            id: place.view,
            geom,
            selected: focused,
            content: ViewContent::Text(TextView {
                buffer: buffer_id,
                version: buffer.version(),
                rows: Vec::new(),
                top_px: 0,
                cursors: Default::default(),
                images: Vec::new(),
            }),
            header: Some(row),
            mode_line: None,
        });
        return Some(BuiltView { sig, snap });
    }
    if let Some(term) = term {
        let title = term.title.as_deref().unwrap_or_default();
        let header = (!title.is_empty()).then(|| header_row(ed, title, place, metrics));
        return Some(terminal(
            ed,
            (place, body_px),
            (focused, preview),
            term,
            header,
            sig,
            memo,
        ));
    }
    let doc = Doc::new(buffer_id, buffer.text(), buffer.version()).decorations(&doc_layer);
    let head = view.scroll_head();
    let scroll = buffer.ext.get::<ScrollPolicy>().copied().unwrap_or(view.scroll);
    if let Some(spot) = on_rows.cursor {
        view.layout.ensure_row_visible(&doc, spot, scroll, 0);
    } else if whole_line {
        // Fit both ends after wrapping at this window's width. If the line is
        // taller than the window, keep the cursor visible.
        let line = buffer.text().line_range(buffer.text().line_of(head));
        let last = buffer.text().grapheme_prev(line.end).max(line.start);
        for pos in [last, line.start, head] {
            view.layout
                .ensure_visible(&doc, pos, ScrollPolicy::Conservative, 0);
        }
    } else if let Some(anchor) = buffer.ext.get::<FollowEnd>()
        && let Some(start) = buffer.anchors().pos(anchor.0)
        && head >= start
    {
        view.layout.follow_end(&doc, start, head);
    } else if buffer.ext.get::<NoCursor>().is_none()
        || buffer.text().line_of(head) != view.layout.top().block
        || view.layout.first_text_row(&doc).is_some()
    {
        // A picture can fill the page. Following its offscreen anchor would undo the wheel scroll.
        view.layout.ensure_visible(&doc, head, scroll, 0);
    }
    let shown = view.layout.shown_bytes(&doc);
    let visible = shown_range(&shown).unwrap_or_else(|| {
        let top = buffer.text().line_range(view.layout.top().block).start;
        top..top
    });
    let ctx = ViewCtx { shown: &shown, ..ctx };
    if let Some(paint) = &inputs.paint {
        let lines = shown_lines(buffer.text(), &shown, &visible);
        let painted = lines
            .into_iter()
            .flat_map(|lines| look::paint_lines(buffer, paint, lines));
        paint_layer.set_lines(painted.collect());
    }
    let mut faces = crate::face::built_realizer(ext).map(FaceMerge);
    let mut top = TopWins;
    let (background, merge): (Rgba, &mut dyn StyleMerge) = match faces.as_mut() {
        Some(faces) => (faces.0.background(), faces),
        None => (DEFAULT_BG, &mut top),
    };
    let highlights = highlights(
        buffer,
        &ctx,
        visible.clone(),
        &paint_layer,
        &inputs.remap,
        &mut reg.hooks.decorators,
        (background, merge),
    );
    let shaped = shaped_region(buffer, &view.sels, visible);
    let mut paint_styles = styles.paint;
    if let Some(region) = inputs.remap.region {
        paint_styles.region = Some(region);
    }
    if !region_drawn(buffer, &view.sels) {
        paint_styles.region = None;
    }
    let mut paint = Paint::new(&view.sels, merge)
        .highlights(&highlights)
        .styles(paint_styles)
        .cursor(cursor)
        .decorations(&paint_layer)
        .rows(on_rows);
    if let Some(ranges) = &shaped {
        paint = paint.shaped_region(ranges);
    }
    if let Some(whitespace) = inputs.whitespace {
        paint = paint.whitespace(whitespace);
    }
    if inputs.indent_width > 0
        && let Some((guides, _)) = styles.guides
    {
        paint = paint.guides(guides, inputs.indent_width);
    }
    let rows = view.layout.build(&doc, &mut paint);
    let bytes_moved = view.shown != shown;
    view.shown = shown;
    let mut geom = place.geom;
    geom.gutter_w = u16::try_from(geom.grid().col_x(rows.gutter_cols)).unwrap_or(u16::MAX);
    let shown = VisibleRange {
        first_line: rows.lines.start,
        last_line: rows.lines.end.saturating_sub(1),
        version: buffer.version(),
        text_cols: view.layout.text_cols(),
    };
    let moved = view.visible.replace(shown) != Some(shown);
    sig.top = view.layout.top();
    sig.hscroll = view.layout.hscroll();
    sig.geom = place.geom;
    geom.scaled_header = scaled_header;
    let header_metrics = if scaled_header { text.0 } else { metrics };
    let header = (header.is_some() || action.is_some()).then(|| {
        buffer_header_row(
            &header.unwrap_or_default(),
            action.zip(side_faces.as_ref()),
            &geom,
            styles.header,
            merge,
            header_metrics,
        )
    });
    let images = ViewImages::of(ext, place.view, &rows.rows);
    let snap = Arc::new(ViewSnap {
        id: place.view,
        geom,
        selected: focused,
        content: ViewContent::Text(TextView {
            buffer: buffer_id,
            version: buffer.version(),
            rows: rows.rows,
            top_px: 0,
            cursors: rows.cursors,
            images,
        }),
        header,
        mode_line: None,
    });
    // Folds can change the bytes providers need even when the first and last lines stay put.
    if (moved || bytes_moved) && look == Look::Window {
        visible_range_changed(ed, place.view, buffer_id, shown);
    }
    Some(BuiltView { sig, snap })
}

/// Merge face stacks so a region background preserves the text colours.
struct FaceMerge<'a>(&'a mut Realizer);

impl StyleMerge for FaceMerge<'_> {
    fn merge(&mut self, under: StyleId, over: StyleId) -> StyleId {
        self.0.merged(under, over)
    }

    fn on_colors(&self, colors: LiteralColors, over: StyleId) -> LiteralColors {
        self.0.on_colors(colors, over)
    }

    fn is_graph(&self, style: StyleId) -> bool {
        self.0
            .style(style)
            .is_some_and(|style| style.flags.contains(StyleFlags::GRAPH))
    }
}

fn shaped_region(buffer: &Buffer, sels: &SelectionSet, within: Range<Pos>) -> Option<Vec<Range<Pos>>> {
    if !sels.region.is_active() || sels.rect || sels.len() != 1 {
        return None;
    }
    let primary = sels.primary();
    crate::select::shape::shaped(buffer, primary.mark?, primary.head, within)
}

fn region_drawn(buffer: &Buffer, sels: &SelectionSet) -> bool {
    let primary = sels.primary();
    match primary.range() {
        Some(region) if sels.region.is_active() && !sels.rect && sels.len() == 1 => {
            crate::select::shape::drawn(buffer, region)
        }
        _ => true,
    }
}

/// Measure both edges on the header's own grid so a resize realigns its right end.
fn buffer_header_row(
    header: &HeaderLine,
    section: Option<(HeaderAction, &crate::view::side::style::Faces)>,
    geom: &ViewGeom,
    style: StyleId,
    merge: &mut dyn StyleMerge,
    metrics: &MetricsTable,
) -> Arc<DisplayRow> {
    if let Some((action, faces)) = section
        && header.prose
        && let Some(prose) = metrics.prose.as_deref()
    {
        return prose_section_header(
            action,
            faces,
            header.left.text.trim(),
            (geom, merge),
            (metrics, prose),
        );
    }
    let (line, bar) = match section {
        Some((action, faces)) => {
            let title = action.section.kind.title().unwrap_or_default();
            let left = crate::view::side::style::header(
                faces,
                !action.section.collapsed,
                title,
                header.left.text.trim(),
                action.focused,
            );
            let line = HeaderLine {
                left,
                prose: header.prose,
                ..HeaderLine::default()
            };
            (Cow::Owned(line), style_for(faces.bar))
        }
        None => (Cow::Borrowed(header), header.face.map_or(style, style_for)),
    };
    let cells = metrics.cols_in(geom.rect.w);
    let mut parts = super::RowParts::default();
    let indent = metrics.cols_in(geom.text_x());
    let right_inset = u32::from(geom.fringe_w[1]) + u32::from(geom.margin_w[1]);
    let right = metrics.cols_in(geom.rect.w.saturating_sub(right_inset));
    let laid = line.layout(indent, right.saturating_sub(indent));
    let styled: Vec<(Range<usize>, StyleId)> = laid
        .faces
        .iter()
        .map(|(range, face)| {
            let over = merge.merge(bar, style_for(*face));
            (range.start as usize..range.end as usize, over)
        })
        .collect();
    parts.push(&laid.text, &styled, bar, (0, cells), metrics);
    if line.prose {
        parts.set_prose();
    }
    finish_header(parts, if section.is_some() { cells + 1 } else { 0 }, bar, metrics)
}

/// The chevron uses grid cells. Measure the title and detail in the proportional font.
fn prose_section_header(
    action: HeaderAction,
    faces: &crate::view::side::style::Faces,
    detail: &str,
    (geom, merge): (&ViewGeom, &mut dyn StyleMerge),
    (metrics, prose): (&MetricsTable, &ned_display::metrics::ProseMetrics),
) -> Arc<DisplayRow> {
    use crate::view::side::style;
    use unicode_segmentation::UnicodeSegmentation;
    let bar = style_for(faces.bar);
    let cells = metrics.cols_in(geom.rect.w);
    let indent = metrics.cols_in(geom.text_x());
    let right = metrics.col_x(cells);
    let (chevron, shape) = style::chevron(!action.section.collapsed);
    let mut parts = super::RowParts::default();
    let drawn = merge.merge(bar, style_for(faces.shape(shape)));
    parts.push(chevron.glyph, &[], drawn, (indent, 1), metrics);
    let pct = ned_display::metrics::scaled_class(geom.text_scale.unwrap_or(100), style::DETAIL_PCT);
    let measure = |text: &str, weight: u16| -> f32 {
        let style = ned_text::ProseStyle::of(weight, false);
        text.graphemes(true).map(|c| prose.cluster(style, c, pct)).sum()
    };
    let title = action.section.kind.title().unwrap_or_default();
    let title_face = if action.focused {
        faces.title.1
    } else {
        faces.title.0
    };
    let mut x = metrics.col_x(indent + u32::try_from(style::INDENT + style::LEAD).unwrap_or(0)) as f32;
    let gap = metrics.col_x(u32::try_from(style::DETAIL_GAP).unwrap_or(1)) as f32;
    for (text, face, weight) in [
        (title, title_face, style::TITLE_WEIGHT),
        (detail, faces.detail, 400),
    ] {
        let w = measure(text, weight);
        if text.is_empty() || x + w > right as f32 {
            break;
        }
        let from = x.round() as u32;
        let to = (x + w).round() as u32;
        let cols = metrics.cols_in(to).saturating_sub(metrics.cols_in(from)).max(1);
        parts.push_prose(text, merge.merge(bar, style_for(face)), (from, to - from, cols));
        x += w + gap;
    }
    finish_header(parts, cells + 1, bar, metrics)
}

fn header_row(ed: &Editor, title: &str, place: &ViewPlace, metrics: &MetricsTable) -> Arc<DisplayRow> {
    let style = style_of(ed, super::HEADER_LINE_FACE);
    let cells = metrics.cols_in(place.geom.rect.w);
    let mut parts = super::RowParts::default();
    parts.push(&format!(" {title}"), &[], style, (0, cells), metrics);
    finish_header(parts, 0, style, metrics)
}

fn finish_header(
    parts: super::RowParts,
    hit: u32,
    style: StyleId,
    metrics: &MetricsTable,
) -> Arc<DisplayRow> {
    let mut row = parts.into_row(ned_display::RowKind::Header, style, metrics);
    if hit == 0 {
        return Arc::new(row);
    }
    row.map.stops = Box::new([ned_display::MapStop {
        x: 0,
        w: metrics.col_x(hit),
        cells: u16::try_from(hit).unwrap_or(u16::MAX),
        bytes: 0,
        target: ned_display::HitTarget::Segment(0),
    }]);
    Arc::new(row.sealed())
}

/// Subtract the frame-sized title before counting scaled terminal rows.
/// Previews must never resize the PTY.
fn terminal(
    ed: &mut Editor,
    (place, body_px): (&ViewPlace, u32),
    (focused, preview): (bool, bool),
    source: TermViewSource,
    header: Option<Arc<DisplayRow>>,
    sig: ViewSig,
    memo: Option<&BuiltView>,
) -> BuiltView {
    let cols = u16::try_from(place.cols).unwrap_or(u16::MAX);
    let cell = (place.geom.cell_w, place.geom.cell_h);
    let header_px = header.as_ref().map_or(0, |h| u32::from(h.height));
    let body = (body_px.saturating_sub(header_px) / u32::from(cell.1.max(1))).max(1);
    let rows = u16::try_from(body).unwrap_or(u16::MAX);
    let shown = memo.and_then(|m| match &m.snap.content {
        ViewContent::Terminal(t) => Some((t.cols, t.rows, (m.snap.geom.cell_w, m.snap.geom.cell_h))),
        ViewContent::Text(_) => None,
    });
    if !preview && shown != Some((cols, rows, cell)) {
        ed.queue_event(
            EventKind::Feature(Arc::from(term::RESIZED)),
            Some(sig.buffer),
            vec![
                Value::Handle(Handle::View(place.view)),
                Value::Int(i64::from(cols)),
                Value::Int(i64::from(rows)),
                Value::Int(i64::from(cell.0)),
                Value::Int(i64::from(cell.1)),
            ],
        );
    }
    let snap = Arc::new(ViewSnap {
        id: place.view,
        geom: place.geom,
        selected: focused,
        content: ViewContent::Terminal(TermView {
            term: source.handle,
            buffer: sig.buffer,
            cols,
            rows,
            preview,
            state: if preview {
                ned_display::TermState::Char
            } else {
                source.state
            },
            overlay: if preview {
                Default::default()
            } else {
                source.overlay
            },
        }),
        header,
        mode_line: None,
    });
    BuiltView { sig, snap }
}

/// The bus delivers only the newest visible range per view after publication.
/// The event carries zero-based line numbers with an inclusive last line.
fn visible_range_changed(ed: &mut Editor, view: ViewId, buffer: BufferId, shown: VisibleRange) {
    ed.queue_event(
        EventKind::ViewVisibleRange,
        Some(buffer),
        vec![
            Value::Handle(Handle::View(view)),
            Value::Int(i64::from(shown.first_line)),
            Value::Int(i64::from(shown.last_line)),
            Value::Int(i64::try_from(shown.version.0).unwrap_or(i64::MAX)),
        ],
    );
}

fn decorators_epoch(decorators: &[InstalledDecorator], ctx: &ViewCtx<'_>) -> u64 {
    let mut h = FxHasher::default();
    for installed in decorators {
        (installed.id, installed.decorator.epoch(ctx)).hash(&mut h);
    }
    h.finish()
}

fn configure(
    view: &mut crate::view::View,
    place: &ViewPlace,
    rows: u32,
    (metrics, sizes): (&MetricsTable, &Arc<SizeTable>),
    inputs: &Inputs,
) {
    let layout = &mut view.layout;
    layout.configure_split(view.buffer, inputs.truncated_split, inputs.wrap);
    let params = LayoutParams {
        text_cols: place.cols,
        cell_w: u32::from(metrics.cell_w.max(1)),
        advance: Some(metrics.grid()),
        cell_h: u32::from(metrics.cell_h.max(1)),
        baseline: u32::from(metrics.baseline),
        tab_width: inputs.tab_width,
        wrap: inputs.wrap,
        marks: inputs.marks,
        sizes: Arc::clone(sizes),
    };
    if layout.numbers() != inputs.numbers {
        layout.set_numbers(inputs.numbers);
    }
    let current = layout.params();
    // The size table is shared per metrics epoch, so its pointer tells whether it changed.
    let same = current.cell_w == params.cell_w
        && current.advance == params.advance
        && current.cell_h == params.cell_h
        && current.baseline == params.baseline
        && current.wrap == params.wrap
        && current.marks == params.marks
        && current.tab_width == params.tab_width
        && Arc::ptr_eq(&current.sizes, &params.sizes)
        && current.text_cols == params.text_cols;
    if !same {
        layout.set_params(params);
    }
    if layout.rows() != rows {
        layout.set_rows(rows);
    }
}

/// Read-only panels use the current row highlight as their cursor.
pub(super) fn cursor_shape(
    ed: &Editor,
    buffer: BufferId,
    (look, panel): (Look, bool),
    focused: bool,
) -> CursorShape {
    if ed.buffers.get(buffer).is_some_and(|b| {
        b.ext.get::<NoCursor>().is_some() || panel && b.flags.contains(BufferFlags::READ_ONLY)
    }) {
        return CursorShape::Hidden;
    }
    match (focused, look) {
        (true, _) => crate::modal::cursor(ed, buffer),
        (false, Look::Window) => CursorShape::Hollow,
        (false, Look::Echo | Look::Prompt) => CursorShape::Hidden,
    }
}

fn shown_parts<'a>(shown: &'a [Range<Pos>], visible: &'a Range<Pos>) -> &'a [Range<Pos>] {
    if shown.is_empty() {
        std::slice::from_ref(visible)
    } else {
        shown
    }
}

/// Skip folded gaps so work scales with the visible parts of a large diff.
fn shown_lines(text: &Text, shown: &[Range<Pos>], visible: &Range<Pos>) -> Vec<Range<u32>> {
    let mut lines: Vec<Range<u32>> = Vec::new();
    for part in shown_parts(shown, visible) {
        let last = part.end.saturating_sub(1).max(part.start);
        let (first, last) = (text.line_of(part.start), text.line_of(last) + 1);
        match lines.last_mut() {
            Some(prev) if first <= prev.end => prev.end = prev.end.max(last),
            _ => lines.push(first..last),
        }
    }
    lines
}

/// Merge underlays below the text and the winning decoration above it,
/// so a bold match preserves the text colour.
fn highlights(
    buffer: &Buffer,
    ctx: &ViewCtx<'_>,
    visible: Range<Pos>,
    paint_layer: &dyn DecorSource,
    remap: &DrawnAs,
    decorators: &mut [InstalledDecorator],
    (background, merge): (Rgba, &mut dyn StyleMerge),
) -> Vec<StyleSpan> {
    let drawn = |face: FaceId| remap.face(face);
    // Scanning the whole visible range would also visit the folded text between rows.
    let parts = shown_parts(ctx.shown, &visible);
    let clip = |range: Range<Pos>, part: &Range<Pos>| range.start.max(part.start)..range.end.min(part.end);
    let mut faces: Vec<StyleSpan> = parts
        .iter()
        .flat_map(|part| {
            buffer
                .spans()
                .runs(part.clone())
                .filter(|(_, props)| props.face.is_some() || props.color.is_some())
                .map(move |(range, props)| StyleSpan {
                    range: clip(range, part),
                    style: props.face.map_or(StyleId::DEFAULT, |face| style_for(drawn(face))),
                    colors: props
                        .color
                        .map(|c| span_colors(c, background))
                        .unwrap_or_default(),
                })
        })
        .filter(|span| !span.range.is_empty())
        .collect();
    let mut layers: Vec<(Range<Pos>, StyleId, i32)> = Vec::new();
    let mut waves = Vec::new();
    let mut underlays: Vec<(Range<Pos>, StyleId, i32)> = Vec::new();
    if !paint_layer.is_empty() {
        for part in parts {
            paint_layer.each(part.clone(), &mut |range, d| {
                let range = clip(range, part);
                if range.is_empty() {
                    return;
                }
                match d.kind {
                    DecorKind::Highlight { face } => {
                        let layer = (range, style_for(drawn(face)), d.priority);
                        if remap.underlines.is_some_and(|ids| ids.0.contains(&face)) {
                            waves.push(layer);
                        } else {
                            layers.push(layer);
                        }
                    }
                    DecorKind::Underlay { face } => {
                        underlays.push((range, style_for(remap.window.map(face)), d.priority));
                    }
                    _ => {}
                }
            });
        }
    }
    if !underlays.is_empty() {
        faces = merged_over(&merged_levels(&mut underlays, merge), &faces, merge);
    }
    let mut sink = HighlightSink::default();
    for installed in decorators.iter_mut() {
        installed.decorator.decorate(ctx, visible.clone(), &mut sink);
    }
    if layers.is_empty() && waves.is_empty() && sink.highlights().is_empty() {
        return faces;
    }
    layers.extend(
        sink.highlights()
            .iter()
            .map(|h| (h.range.clone(), style_for(drawn(h.face)), h.priority)),
    );
    merged_over(&faces, &flatten(&layers, &waves, merge), merge)
}

/// Both inputs must be sorted and internally disjoint.
fn merged_over(under: &[StyleSpan], over: &[StyleSpan], merge: &mut dyn StyleMerge) -> Vec<StyleSpan> {
    if over.is_empty() {
        return under.to_vec();
    }
    if under.is_empty() {
        return over.to_vec();
    }
    let mut bounds: Vec<Pos> = under
        .iter()
        .chain(over)
        .flat_map(|span| [span.range.start, span.range.end])
        .collect();
    bounds.sort_unstable();
    bounds.dedup();
    let (mut below, mut above) = (under.iter().peekable(), over.iter().peekable());
    let mut out = Vec::with_capacity(under.len() + over.len());
    for piece in bounds.windows(2) {
        let (from, to) = (piece[0], piece[1]);
        let covering = |spans: &mut std::iter::Peekable<std::slice::Iter<'_, StyleSpan>>| {
            while spans.next_if(|span| span.range.end <= from).is_some() {}
            spans
                .peek()
                .filter(|span| span.range.start <= from)
                .map(|span| (span.style, span.colors))
        };
        let (style, colors) = match (covering(&mut below), covering(&mut above)) {
            (Some((under, colors)), Some((over, top))) => {
                let inline = if colors == LiteralColors::default() {
                    top
                } else {
                    merge.on_colors(colors, over)
                };
                let style = if over == StyleId::DEFAULT && top != LiteralColors::default() {
                    under
                } else {
                    merge.merge(under, over)
                };
                (style, inline)
            }
            (Some(span), None) | (None, Some(span)) => span,
            (None, None) => continue,
        };
        push_span(&mut out, from..to, style, colors);
    }
    out
}

/// Merge in priority order. Later ranges win ties.
fn merged_levels(layers: &mut [(Range<Pos>, StyleId, i32)], merge: &mut dyn StyleMerge) -> Vec<StyleSpan> {
    layers.sort_by_key(|(_, _, priority)| *priority);
    let mut out = Vec::new();
    for level in layers.chunk_by(|a, b| a.2 == b.2) {
        out = merged_over(&out, &flatten(level, &[], merge), merge);
    }
    out
}

/// The strongest diagnostic adds its wave to syntax. A higher-priority
/// highlight such as search or a matching parenthesis still wins outright.
fn flatten(
    layers: &[(Range<Pos>, StyleId, i32)],
    waves: &[(Range<Pos>, StyleId, i32)],
    merge: &mut dyn StyleMerge,
) -> Vec<StyleSpan> {
    let mut events = Vec::with_capacity((layers.len() + waves.len()) * 2);
    for (is_wave, spans) in [(false, layers), (true, waves)] {
        for (i, (range, ..)) in spans.iter().enumerate() {
            if range.start < range.end {
                events.push((range.start, true, is_wave, i));
                events.push((range.end, false, is_wave, i));
            }
        }
    }
    // At one position, ranges that end leave before ranges that start come in.
    events.sort_unstable();
    let mut active: BTreeSet<(i32, usize)> = BTreeSet::new();
    let mut active_waves: BTreeSet<(i32, usize)> = BTreeSet::new();
    let mut out: Vec<StyleSpan> = Vec::new();
    let mut at = 0;
    for (pos, starts, is_wave, i) in events {
        if pos > at {
            let top = active.last().map(|&(p, i)| (p, layers[i].1));
            let wave = active_waves.last().map(|&(p, i)| (p, waves[i].1));
            let style = match (top, wave) {
                (Some((p, face)), Some((q, wave))) if q > p => Some(merge.merge(face, wave)),
                (Some((_, face)), _) | (None, Some((_, face))) => Some(face),
                (None, None) => None,
            };
            if let Some(style) = style {
                push_span(&mut out, at..pos, style, LiteralColors::default());
            }
            at = pos;
        }
        let (set, spans) = if is_wave {
            (&mut active_waves, waves)
        } else {
            (&mut active, layers)
        };
        let key = (spans[i].2, i);
        if starts {
            set.insert(key);
        } else {
            set.remove(&key);
        }
    }
    out
}

fn push_span(out: &mut Vec<StyleSpan>, range: Range<Pos>, style: StyleId, colors: LiteralColors) {
    match out.last_mut() {
        Some(last) if last.range.end == range.start && last.style == style && last.colors == colors => {
            last.range.end = range.end;
        }
        _ => out.push(StyleSpan { range, style, colors }),
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(out: &[StyleSpan]) -> Vec<(Range<Pos>, u32)> {
        out.iter().map(|s| (s.range.clone(), s.style.0)).collect()
    }

    #[test]
    fn search_and_matching_parentheses_still_win_over_diagnostics() {
        let layers = [
            (0..8, StyleId(1), 0),
            (2..6, StyleId(2), 200),
            (3..4, StyleId(3), 1000),
        ];
        let waves = [(1..7, StyleId(4), 30)];
        assert_eq!(
            spans(&flatten(&layers, &waves, &mut TopWins)),
            [
                (0..1, 1),
                (1..2, 4),
                (2..3, 2),
                (3..4, 3),
                (4..6, 2),
                (6..7, 4),
                (7..8, 1)
            ]
        );
    }

    #[test]
    fn the_highest_priority_wins_and_equal_neighbours_merge() {
        let (face, low, high) = (StyleId(1), StyleId(2), StyleId(3));
        for (layers, expected) in [
            (
                vec![
                    (0..10, face, i32::MIN),
                    (2..8, low, 0),
                    (4..6, high, 5),
                    (6..8, high, 5),
                    (12..14, low, 0),
                ],
                vec![(0..2, 1), (2..4, 2), (4..8, 3), (8..10, 1), (12..14, 2)],
            ),
            (
                vec![(0..4, face, 0), (2..6, low, 0), (3..3, high, 9)],
                vec![(0..2, 1), (2..6, 2)],
            ),
        ] {
            assert_eq!(
                spans(&flatten(&layers, &[], &mut TopWins)),
                expected,
                "{layers:?}"
            );
        }
    }
}
